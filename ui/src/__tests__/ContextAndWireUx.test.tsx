import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { HubApiClient } from "../api/client";
import {
  activeSessionStillCurrent,
  App,
  computeUnreadByAgent,
  countUnseenAssistantTurns,
  isUserDirectedAssistantTurn,
  LAST_SEEN_ASSISTANT_TURN_STORAGE_KEY,
  OPTIMISTIC_PROMPT_BUSY_MAX_MS,
  OPTIMISTIC_PROMPT_TTL_MS,
  pruneOptimisticPrompts,
  preserveOptimisticTurn,
  resolvePromptSentAtMs,
  ROSTER_POLL_INTERVAL_MS,
  THEME_STORAGE_KEY,
  transcriptPollIntervalMs,
} from "../App";
import { HubWsClient } from "../api/ws";
import { parseVendorCatalogResponse } from "../api/vendors";
import {
  ALWAYS_SEND_NOW_STORAGE_KEY,
  ChatPane,
  coalesceTurnsWithToolOutputs,
  computeLastTurnKey,
  DRAFT_STORAGE_PREFIX,
  formatTokenCount,
  estimateSessionContextUsage,
  hasNewTurnActivity,
} from "../components/ChatPane";
import { ThinkingBlock } from "../components/ThinkingBlock";
import { summarizeWireContent } from "../components/TurnCard";
import { promptReceiptMatchesTarget, type DiscoveredSessionSummary, type PromptRequest, type PromptResponse, type SessionTranscriptResponse, type TranscriptTurn } from "../types/api";
import { TEST_PROJECTS, TEST_WORKSPACE_AGENTS } from "./fixtures/testAgents";
import { goldenCatalogJson, launchVendors } from "./fixtures/vendors";

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((complete) => { resolve = complete; });
  return { promise, resolve };
}

function turn(partial: Partial<TranscriptTurn> & { index: number }): TranscriptTurn {
  return {
    role: "assistant",
    content: "",
    thinking: null,
    tool_calls: [],
    ...partial,
  };
}

describe("collapsible Wire cards", () => {
  it("collapses wire turns by default with a Subject summary and expands on toggle", () => {
    const wireTurns: TranscriptTurn[] = [
      turn({
        index: 3,
        role: "wire:jarvis",
        content: [
          "Subject: PR #61 approved — ready to merge",
          "",
          "CI is green on the branch.",
          "Merge when ready.",
        ].join("\n"),
      }),
    ];

    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={wireTurns}
        onSendPrompt={vi.fn()}
      />,
    );

    const card = screen.getByTestId("turn-card-3");
    const toggle = within(card).getByTestId("wire-output-toggle");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveTextContent("Wire · jarvis — PR #61 approved — ready to merge");
    expect(toggle).toHaveTextContent("(4 lines)");
    expect(within(card).queryByText(/CI is green on the branch/)).toBeNull();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(within(card).getByText(/CI is green on the branch/)).toBeInTheDocument();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(within(card).queryByText(/CI is green on the branch/)).toBeNull();
  });

  it("falls back to the first non-empty line when no Subject is present", () => {
    const wireTurns: TranscriptTurn[] = [
      turn({
        index: 0,
        role: "wire:felicia",
        content: "\nBackend PR is up for the state endpoints.\nDetails follow here.",
      }),
    ];

    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={wireTurns}
        onSendPrompt={vi.fn()}
      />,
    );

    const toggle = screen.getByTestId("wire-output-toggle");
    expect(toggle).toHaveTextContent("Backend PR is up for the state endpoints.");
    expect(screen.queryByText(/Details follow here/)).toBeNull();
  });

  it("truncates a >80-char Subject with an ellipsis", () => {
    const subject = "x".repeat(100);
    const summary = summarizeWireContent(`Subject: ${subject}\nBody line.`, "jarvis");
    expect(summary).toBe(`Wire · jarvis — ${"x".repeat(80)}… (2 lines)`);
    expect(summary).not.toContain(subject);
  });
});

describe("background task output guard", () => {
  it("renders mislabeled background task completions as collapsed Tool Output, not Operator", () => {
    const turns: TranscriptTurn[] = [
      turn({
        index: 5,
        role: "user",
        content: [
          'Task id "bash-42" finished with result:',
          "Command exited with code 0.",
          "",
          "Command output:",
          "cargo test passed 42 tests",
        ].join("\n"),
      }),
    ];

    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={turns}
        onSendPrompt={vi.fn()}
      />,
    );

    expect(screen.getByText("Tool Output")).toBeInTheDocument();
    expect(screen.queryByText("Operator")).toBeNull();
    const toggle = screen.getByTestId("turn-tool-output-toggle-5");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(toggle).toHaveTextContent(/Tool \/ Terminal Output \(5 lines\)/);
    expect(toggle).toHaveTextContent(/Command exited with code 0/);
    expect(screen.queryByText(/cargo test passed 42 tests/)).toBeNull();

    fireEvent.click(toggle);
    expect(screen.getByText(/cargo test passed 42 tests/)).toBeInTheDocument();
  });
});

describe("estimateSessionContextUsage", () => {
  it("returns no usage and no maximum for an empty transcript with no server usage", () => {
    expect(estimateSessionContextUsage([])).toEqual({
      usedTokens: null,
      maxTokens: null,
      percent: null,
      source: null,
      offeredWindows: [],
      estimated: false,
    });
  });

  it("estimates overhead plus content, thinking, and tool calls as used tokens only", () => {
    const usage = estimateSessionContextUsage([turn({ index: 0, content: "x".repeat(400) })]);
    // 12_000 overhead + ceil((400 + 0 + 2) / 4) for content + "[]" tool calls.
    expect(usage.usedTokens).toBe(12_101);
    expect(usage.estimated).toBe(true);
    // The estimate never invents a window: no maximum and no percent.
    expect(usage.maxTokens).toBeNull();
    expect(usage.percent).toBeNull();
    expect(usage.source).toBeNull();
  });

  it("resets the estimate at the last compaction boundary", () => {
    const usage = estimateSessionContextUsage([
      turn({ index: 0, content: "x".repeat(360_000) }),
      turn({ index: 1, content: "[Compacted context] Earlier work summary." }),
      turn({ index: 2, content: "Next step." }),
    ]);
    // Only the boundary turn and the short follow-up count toward usage.
    expect(usage.usedTokens).toBeLessThan(13_000);
  });

  it("takes the maximum, percent, source and offered sizes only from the server usage", () => {
    expect(
      estimateSessionContextUsage([turn({ index: 0, content: "hi" })], {
        used_tokens: 150_000,
        max_tokens: 200_000,
      }),
    ).toEqual({
      usedTokens: 150_000,
      maxTokens: 200_000,
      percent: 75,
      source: null,
      offeredWindows: [],
      estimated: false,
    });
    expect(
      estimateSessionContextUsage([], {
        used_tokens: 5,
        max_tokens: 256_000,
        source: "catalog",
        offered_windows: [256_000, 500_000],
      }),
    ).toMatchObject({ source: "catalog", offeredWindows: [256_000, 500_000] });
    // A percent above 100 is capped.
    expect(
      estimateSessionContextUsage([], { used_tokens: 300_000, max_tokens: 200_000 }).percent,
    ).toBe(100);
    // A server maximum of zero names no window.
    expect(
      estimateSessionContextUsage([], { used_tokens: 7, max_tokens: 0, source: "assumed" }),
    ).toMatchObject({ usedTokens: 7, maxTokens: null, percent: null, source: null });
  });

  it("formats token counts", () => {
    expect(formatTokenCount(1_000_000)).toBe("1m");
    expect(formatTokenCount(1_500_000)).toBe("1.5m");
    expect(formatTokenCount(500_000)).toBe("500k");
    expect(formatTokenCount(200_000)).toBe("200k");
  });
});

describe("queue authority", () => {
  it("keeps a shared peer's queue visible without mutation controls, even when the label matches", () => {
    const { rerender } = render(
      <ChatPane
        authority={{ tier: "owner", login: "owner" }}
        agentName="queue-fixture"
        adapter="claude"
        sessionId="queue-authority-fixture"
        queue={[{ id: "queue-auth", session_id: "queue-authority-fixture", by: "owner", prompt: "Visible queued work", created_at: "now" }]}
        turns={[]}
      />,
    );
    expect(screen.getByTestId("queued-edit-queue-auth")).toBeInTheDocument();
    rerender(
      <ChatPane
        authority={{ tier: "peer", agent: "owner" }}
        agentName="queue-fixture"
        adapter="claude"
        sessionId="queue-authority-fixture"
        queue={[{ id: "queue-auth", session_id: "queue-authority-fixture", by: "owner", prompt: "Visible queued work", created_at: "now" }]}
        turns={[]}
      />,
    );
    expect(screen.getByText("Visible queued work")).toBeInTheDocument();
    expect(screen.queryByTestId("queued-edit-queue-auth")).toBeNull();
    expect(screen.queryByTestId("queued-send-now-queue-auth")).toBeNull();
    expect(screen.queryByTestId("queued-cancel-queue-auth")).toBeNull();
  });
});

describe("Compact Context button", () => {
  it("shows the meter and keeps compact disabled below 50%", () => {
    const { rerender } = render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Hello" })]}
        onSendPrompt={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("context-level-meter")).toBeNull();
    rerender(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Hello" })]}
        contextUsage={{ used_tokens: 40_000, max_tokens: 200_000, source: "reported" }}
        agentSettingsOpen={true}
        onSendPrompt={vi.fn()}
      />,
    );
    expect(screen.getByTestId("context-level-meter")).toHaveTextContent(/Context:/);
    const btn = screen.getByTestId("compact-context-btn") as HTMLButtonElement;
    expect(btn).toBeDisabled();
    expect(btn.title).toMatch(/50%/);
  });

  it("enables at >= 50%, checkpoints best-effort, and dispatches /compact immediately", async () => {
    const checkpointCalls: string[] = [];
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url === "/api/v1/state/checkpoint" && init?.method === "POST") {
        checkpointCalls.push(url);
        expect(JSON.parse(String(init.body))).toEqual({
          summary: "Pre-compaction automatic checkpoint from FerroDeck",
        });
        return new Response(
          JSON.stringify({
            entry: { id: "e1" },
            branch: "refs/heads/fl/state",
            head_sha: "abc1234",
            dirty_files: 0,
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
    });
    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const onSendPrompt = vi.fn(async () => ({ session_id: "sess-ferris-01", delivered: true }));

    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter={null}
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Hello" })]}
        contextUsage={{ used_tokens: 102_000, max_tokens: 200_000, source: "reported" }}
        agentSettingsOpen={true}
        onSendPrompt={onSendPrompt}
        apiClient={apiClient}
      />,
    );

    expect(screen.getByTestId("context-level-meter")).toHaveTextContent(/51%/);
    const btn = screen.getByTestId("compact-context-btn") as HTMLButtonElement;
    expect(btn).not.toBeDisabled();

    fireEvent.click(btn);

    await waitFor(() => {
      expect(onSendPrompt).toHaveBeenCalledWith(
        "sess-ferris-01",
        expect.objectContaining({ prompt: "/compact", send_now: true }),
      );
    });
    expect(checkpointCalls).toEqual(["/api/v1/state/checkpoint"]);
    expect(await screen.findByTestId("compact-feedback")).toHaveTextContent("Sent /compact");
  });

  it.each([
    ["callback", "refused"], ["callback", "unconfirmed"], ["callback", undefined],
    ["HTTP", "refused"], ["HTTP", "unconfirmed"], ["HTTP", undefined],
  ] as const)("does not show compaction success for a %s receipt without acceptance (%s)", async (route, stage) => {
    const receipt = {
      session_id: "compact-receipt-fixture",
      ...(stage ? { delivery_stage: stage, delivered: false } : {}),
      ...(stage === "refused" ? { delivery_error: "Adapter refused compaction" } : {}),
    };
    const apiClient = new HubApiClient();
    vi.spyOn(apiClient, "createStateCheckpoint").mockResolvedValue({} as never);
    vi.spyOn(apiClient, "sendSessionPrompt").mockResolvedValue(receipt);
    render(
      <ChatPane
        agentName="compact-fixture"
        adapter="claude"
        sessionId="compact-receipt-fixture"
        contextUsage={{ used_tokens: 150_000, max_tokens: 200_000, source: "reported" }}
        agentSettingsOpen
        turns={[]}
        apiClient={apiClient}
        onSendPrompt={route === "callback" ? async () => receipt : undefined}
      />,
    );
    fireEvent.click(screen.getByTestId("compact-context-btn"));
    await screen.findByText(stage === "refused" ? "Adapter refused compaction" : /Delivery unconfirmed/);
    expect(screen.queryByText("Sent /compact")).toBeNull();
    expect(screen.queryByTestId("turn-card-0")).toBeNull();
  });

  it("still dispatches /compact when the checkpoint call fails", async () => {
    const fetchImpl = vi.fn(async () =>
      new Response(JSON.stringify({ error: "checkpoint unavailable" }), { status: 500 }),
    );
    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const onSendPrompt = vi.fn(async () => undefined);

    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter={null}
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Hello" })]}
        contextUsage={{ used_tokens: 102_000, max_tokens: 200_000, source: "reported" }}
        agentSettingsOpen={true}
        onSendPrompt={onSendPrompt}
        apiClient={apiClient}
      />,
    );

    fireEvent.click(screen.getByTestId("compact-context-btn"));

    await waitFor(() => {
      expect(onSendPrompt).toHaveBeenCalledWith(
        "sess-ferris-01",
        expect.objectContaining({ prompt: "/compact", send_now: true }),
      );
    });
  });
});

describe("ThinkingBlock live activity", () => {
  it('shows the collapsed "Thinking..." label and expands to thinking-content', () => {
    render(<ThinkingBlock thinking="First inspect the hub health endpoint." />);

    const toggle = screen.getByRole("button", { name: /Thinking\.\.\./i });
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("thinking-content")).toBeNull();
    expect(screen.queryByTestId("thinking-activity-dot")).toBeNull();

    fireEvent.click(toggle);
    expect(toggle).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByTestId("thinking-content")).toHaveTextContent(
      "First inspect the hub health endpoint.",
    );
  });

  it("renders the activity animation dot only when isActive", () => {
    const { rerender } = render(
      <ThinkingBlock thinking="Working through the plan." isActive />,
    );
    expect(screen.getByTestId("thinking-block")).toHaveAttribute("data-active", "true");
    expect(screen.getByTestId("thinking-activity-dot")).toBeInTheDocument();

    rerender(<ThinkingBlock thinking="Working through the plan." />);
    expect(screen.getByTestId("thinking-block")).toHaveAttribute("data-active", "false");
    expect(screen.queryByTestId("thinking-activity-dot")).toBeNull();
  });

  it("shows a live thinking indicator while busy when the last turn has no thinking", () => {
    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Ship it" })]}
        isBusy
        onSendPrompt={vi.fn()}
      />,
    );

    const live = screen.getByTestId("live-thinking-indicator");
    expect(within(live).getByText(/Thinking\.\.\./)).toBeInTheDocument();
    expect(within(live).getByTestId("thinking-activity-dot")).toBeInTheDocument();
  });

  it("marks the last turn active instead of a live indicator when it already thinks", () => {
    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={[
          turn({ index: 0, role: "user", content: "Ship it" }),
          turn({ index: 1, content: "Working", thinking: "Planning the change." }),
        ]}
        isBusy
        onSendPrompt={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(screen.getByTestId("thinking-activity-dot")).toBeInTheDocument();
  });

  it("shows no live indicator when idle", () => {
    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        adapter="claude"
        sessionId="sess-ferris-01"
        turns={[turn({ index: 0, role: "user", content: "Ship it" })]}
        onSendPrompt={vi.fn()}
      />,
    );

    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(screen.queryByTestId("thinking-activity-dot")).toBeNull();
  });
});

describe("windowed transcript auto-scroll keys", () => {
  const windowed = (lastIndex: number, lastContent = "done") =>
    Array.from({ length: 250 }, (_, i) =>
      turn({
        index: lastIndex - 249 + i,
        content: i === 249 ? lastContent : `turn ${i}`,
      }),
    );

  it("detects activity when the 250-turn window slides at constant length", () => {
    const before = windowed(400);
    const after = windowed(401);
    expect(after.length).toBe(before.length);
    expect(
      hasNewTurnActivity(before.length, computeLastTurnKey(before), after),
    ).toBe(true);
  });

  it("detects streaming growth of the last turn and ignores an unchanged tail", () => {
    const before = windowed(400, "partial");
    const grown = windowed(400, "partial plus more streamed text");
    expect(
      hasNewTurnActivity(before.length, computeLastTurnKey(before), grown),
    ).toBe(true);
    expect(
      hasNewTurnActivity(before.length, computeLastTurnKey(before), before),
    ).toBe(false);
    expect(hasNewTurnActivity(0, "", [])).toBe(false);
  });
});

describe("optimistic prompt preservation", () => {
  const diskTurns = [turn({ index: 7, role: "assistant", content: "Earlier reply" })];

  it("prunes a queued operator prompt once its transcript user turn is on disk", () => {
    const pending = { content: "Can you update the branch?", sentAt: Date.parse("2026-11-12T17:13:46.518Z") };
    const disk = [turn({ index: 8, role: "user", content: pending.content, created_at: "2026-11-12T17:13:46.518Z" })];
    expect(pruneOptimisticPrompts([pending], disk, pending.sentAt + 1000)).toEqual([]);
    expect(preserveOptimisticTurn(disk, pending, pending.sentAt + 1000)).toBe(disk);
  });

  it("does not append an unmatched optimistic prompt after a later on-disk user turn", () => {
    const pending = { content: "Can you update the branch?", sentAt: Date.parse("2026-11-12T17:13:46.518Z") };
    const disk = [
      turn({ index: 8, role: "user", content: "There is a CI failure", created_at: "2026-11-12T17:15:53.000Z" }),
      turn({ index: 9, role: "assistant", content: "Checking", created_at: "2026-11-12T17:16:29.000Z" }),
    ];
    expect(preserveOptimisticTurn(disk, pending, pending.sentAt + 180_000)).toBe(disk);
  });

  it("keeps unmatched prompts visible when the server clock is ahead within the applicable skew", () => {
    const sentAt = Date.parse("2026-11-12T17:13:46.518Z");
    for (const [anchored, aheadMs] of [[false, 10_000], [true, 1_000]] as const) {
      const pending = { content: "New prompt", sentAt, sentAtAnchored: anchored };
      const disk = [turn({ index: 8, role: "user", content: "Earlier prompt", created_at: new Date(sentAt + aheadMs).toISOString() })];
      expect(preserveOptimisticTurn(disk, pending, sentAt + 11_000).map((item) => item.content)).toContain("New prompt");
    }
  });

  it("orders unmatched pending prompts before later disk user turns within clock skew", () => {
    const sentAt = Date.parse("2026-11-12T17:13:46.518Z");
    const disk = [
      turn({ index: 8, role: "assistant", content: "Before", created_at: new Date(sentAt - 1000).toISOString() }),
      turn({ index: 9, role: "user", content: "Later prompt", created_at: new Date(sentAt + 10_000).toISOString() }),
    ];
    const pending = [{ content: "Second pending", sentAt: sentAt + 1000 }, { content: "First pending", sentAt }];
    const merged = preserveOptimisticTurn(disk, pending, sentAt + 11_000);
    expect(merged.map((item) => item.content)).toEqual(["Before", "First pending", "Second pending", "Later prompt"]);
    expect(merged.filter((item) => item.content === "Before" || item.content === "Later prompt").map((item) => item.index)).toEqual([8, 9]);
    expect(new Set(merged.map((item) => item.index)).size).toBe(merged.length);
  });

  it("renders pending prompts without a fabricated transcript number", () => {
    const sentAt = Date.parse("2026-11-12T17:13:46.518Z");
    const disk = [turn({ index: 9, role: "assistant", content: "Later", created_at: new Date(sentAt + 1000).toISOString() })];
    const merged = preserveOptimisticTurn(disk, { content: "Pending prompt", sentAt }, sentAt + 2000);
    render(<ChatPane agentName="ferris" agentDisplayName="Ferris" adapter="claude" sessionId="session" turns={merged} onSendPrompt={vi.fn()} />);
    const pendingCard = screen.getByTestId(`turn-card-${merged[0].index}`);
    expect(within(pendingCard).getByText("Pending prompt")).toBeInTheDocument();
    expect(within(pendingCard).queryByText(`#${merged[0].index}`)).toBeNull();
    expect(within(screen.getByTestId("turn-card-9")).getByText("#9")).toBeInTheDocument();
  });

  it("keeps assistant tool calls and their outputs grouped across a pending prompt", () => {
    const sentAt = Date.parse("2026-11-12T17:13:46.518Z");
    const disk = [
      turn({ index: 7, content: "Running", tool_calls: [{ name: "Bash", arguments: {} }], created_at: new Date(sentAt - 1000).toISOString() }),
      turn({ index: 8, role: "tool", content: "Tool result", created_at: new Date(sentAt + 1000).toISOString() }),
      turn({ index: 9, role: "user", content: "Later", created_at: new Date(sentAt + 10_000).toISOString() }),
    ];
    const merged = preserveOptimisticTurn(disk, { content: "Pending prompt", sentAt }, sentAt + 11_000);
    const groups = coalesceTurnsWithToolOutputs(merged);
    expect(groups[0].turn).toBe(disk[0]);
    expect(groups[0].attachedToolOutputs).toEqual([disk[1]]);
    expect(groups.map((group) => group.turn.content)).toEqual(["Running", "Pending prompt", "Later"]);
  });

  it("suppresses unmatched prompts after a user turn beyond the applicable skew", () => {
    const sentAt = Date.parse("2026-11-12T17:13:46.518Z");
    for (const [anchored, aheadMs] of [[false, 30_001], [true, 2_001]] as const) {
      const pending = { content: "New prompt", sentAt, sentAtAnchored: anchored };
      const disk = [turn({ index: 8, role: "user", content: "Later prompt", created_at: new Date(sentAt + aheadMs).toISOString() })];
      expect(preserveOptimisticTurn(disk, pending, sentAt + 31_000)).toBe(disk);
    }
  });

  it("keeps a fresh optimistic user turn that disk does not have yet", () => {
    const merged = preserveOptimisticTurn(
      diskTurns,
      { content: "Ship it", sentAt: 1_000 },
      3_000,
    );
    expect(merged).toHaveLength(2);
    expect(merged[1]).toMatchObject({ role: "user", content: "Ship it" });
  });

  it("drops the optimistic turn once it reaches the disk tail or ages out past 5 minutes", () => {
    const onDisk = [
      ...diskTurns,
      turn({ index: 8, role: "user", content: "Ship it" }),
    ];
    expect(
      preserveOptimisticTurn(onDisk, { content: "Ship it", sentAt: 1_000 }, 3_000),
    ).toBe(onDisk);
    expect(
      preserveOptimisticTurn(diskTurns, { content: "Ship it", sentAt: 1_000 }, 30_000),
    ).toHaveLength(2);
    expect(
      preserveOptimisticTurn(diskTurns, { content: "Ship it", sentAt: 1_000 }, 62_000),
    ).toHaveLength(2);
    expect(
      preserveOptimisticTurn(diskTurns, { content: "Ship it", sentAt: 1_000 }, 302_000),
    ).toBe(diskTurns);
    expect(preserveOptimisticTurn(diskTurns, null, 3_000)).toBe(diskTurns);
  });

  it("does not append the optimistic turn after switching agents", () => {
    expect(
      preserveOptimisticTurn(
        diskTurns,
        { content: "Ship it", sentAt: 1_000, agentKey: "ferris" },
        3_000,
        "jarvis",
      ),
    ).toBe(diskTurns);
    const merged = preserveOptimisticTurn(
      diskTurns,
      { content: "Ship it", sentAt: 1_000, agentKey: "ferris" },
      3_000,
      "ferris",
    );
    expect(merged).toHaveLength(2);
    expect(merged[1]).toMatchObject({ role: "user", content: "Ship it" });
  });

  it("does not carry an optimistic prompt between sessions of the same agent", () => {
    const prompt = { content: "private to A", sentAt: 1_000, agentKey: "ferris", sessionId: "session-a" };
    expect(preserveOptimisticTurn(diskTurns, prompt, 3_000, "ferris", "session-b")).toBe(diskTurns);
    expect(preserveOptimisticTurn(diskTurns, prompt, 3_000, "ferris", "session-a")).toHaveLength(2);
  });

  it("carries a prompt recorded before the session id resolved to the resolved id", () => {
    const resolved = "72e7cfb2-13cc-4e34-8b49-ee789472fdc6";
    for (const sessionId of [undefined, "claude-felix-2027881"]) {
      const prompt = { content: "Hello", sentAt: 1_000, agentKey: "felix", sessionId };
      expect(preserveOptimisticTurn(diskTurns, prompt, 3_000, "felix", resolved)).toHaveLength(2);
      // Another agent, or a canonical id of another session, still does not inherit it.
      expect(preserveOptimisticTurn(diskTurns, prompt, 3_000, "ferris", resolved)).toBe(diskTurns);
      const kept = pruneOptimisticPrompts([prompt], diskTurns, 3_000, "felix", resolved);
      expect(kept).toHaveLength(1);
      expect(kept[0].sessionId).toBe(resolved);
    }
    const canonical = { content: "Hello", sentAt: 1_000, agentKey: "felix", sessionId: resolved };
    expect(
      preserveOptimisticTurn(diskTurns, canonical, 3_000, "felix", "11111111-2222-4333-8444-555555555555"),
    ).toBe(diskTurns);
    const hexLetterUuid = "deadbeef-1234-4abc-8def-123456789012";
    const hexLetterPrompt = { content: "Hello", sentAt: 1_000, agentKey: "felix", sessionId: hexLetterUuid };
    expect(preserveOptimisticTurn(diskTurns, hexLetterPrompt, 3_000, "felix", resolved)).toBe(diskTurns);
    expect(pruneOptimisticPrompts([hexLetterPrompt], diskTurns, 3_000, "felix", resolved)[0].sessionId).toBe(
      hexLetterUuid,
    );
  });

  it("does not restamp another agent's unresolved prompt to the active agent's session id", () => {
    const resolved = "72e7cfb2-13cc-4e34-8b49-ee789472fdc6";
    const other = { content: "for ferris", sentAt: 1_000, agentKey: "ferris", sessionId: undefined };
    const kept = pruneOptimisticPrompts([other], diskTurns, 3_000, "felix", resolved);
    expect(kept).toHaveLength(1);
    expect(kept[0].sessionId).toBeUndefined();
    const own = { content: "for felix", sentAt: 1_000, agentKey: "felix", sessionId: undefined };
    expect(pruneOptimisticPrompts([own], diskTurns, 3_000, "felix", resolved)[0].sessionId).toBe(resolved);
  });

  it("keeps recording a send whose active session id resolved mid-flight, not one that switched", () => {
    const resolved = "72e7cfb2-13cc-4e34-8b49-ee789472fdc6";
    const hexLetterUuid = "deadbeef-1234-4abc-8def-123456789012";
    expect(activeSessionStillCurrent(null, resolved, "felix")).toBe(true);
    expect(activeSessionStillCurrent("claude-felix-2027881", resolved, resolved)).toBe(true);
    expect(activeSessionStillCurrent(resolved, resolved, resolved)).toBe(true);
    expect(activeSessionStillCurrent(resolved, "11111111-2222-4333-8444-555555555555", resolved)).toBe(false);
    expect(activeSessionStillCurrent(hexLetterUuid, resolved, hexLetterUuid)).toBe(false);
    expect(activeSessionStillCurrent(resolved, null, resolved)).toBe(false);
    expect(activeSessionStillCurrent(resolved, resolved, "other-target")).toBe(false);
  });

  it("allows a successful persona or synthetic target to resolve to a concrete session", () => {
    const receipt = { session_id: "72e7cfb2-13cc-4e34-8b49-ee789472fdc6", delivered: true } as const;
    expect(promptReceiptMatchesTarget("felix", null, receipt)).toBe(true);
    expect(promptReceiptMatchesTarget("felix", "other-concrete-id", receipt)).toBe(true);
    expect(promptReceiptMatchesTarget("claude-felix-2027881", "claude-felix-2027881", receipt)).toBe(true);
    expect(promptReceiptMatchesTarget("other-concrete-id", "other-concrete-id", receipt)).toBe(false);
  });

  it("keeps an expired optimistic prompt while the session is busy, up to a hard cap", () => {
    const prompt = { content: "Still working", sentAt: 1_000, agentKey: "felix" };
    const otherAgentPrompt = { content: "Other agent expired", sentAt: 1_000, agentKey: "ferris" };
    const otherSessionPrompt = {
      content: "Other session expired",
      sentAt: 1_000,
      agentKey: "felix",
      sessionId: "11111111-2222-4333-8444-555555555555",
    };
    const late = 1_000 + OPTIMISTIC_PROMPT_TTL_MS + 1;
    expect(preserveOptimisticTurn(diskTurns, prompt, late, "felix")).toBe(diskTurns);
    expect(preserveOptimisticTurn(diskTurns, prompt, late, "felix", undefined, true)).toHaveLength(2);
    expect(pruneOptimisticPrompts([prompt], diskTurns, late, "felix", undefined, true)).toHaveLength(1);
    expect(pruneOptimisticPrompts([prompt], diskTurns, late, "felix", undefined, false)).toHaveLength(0);
    expect(
      pruneOptimisticPrompts(
        [prompt, otherAgentPrompt, otherSessionPrompt],
        diskTurns,
        late,
        "felix",
        "72e7cfb2-13cc-4e34-8b49-ee789472fdc6",
        true,
      ),
    ).toEqual([
      { ...prompt, sessionId: "72e7cfb2-13cc-4e34-8b49-ee789472fdc6" },
    ]);
    const beyondCap = 1_000 + OPTIMISTIC_PROMPT_BUSY_MAX_MS + 1;
    expect(preserveOptimisticTurn(diskTurns, prompt, beyondCap, "felix", undefined, true)).toBe(diskTurns);
  });

  it("recognizes an on-disk user turn that wraps the prompt via substring match", () => {
    const wrappedOnDisk = [
      ...diskTurns,
      turn({ index: 8, role: "user", content: "<USER_REQUEST>\nShip it\n</USER_REQUEST>" }),
    ];
    expect(
      preserveOptimisticTurn(
        wrappedOnDisk,
        { content: "Ship it", sentAt: 1_000 },
        3_000,
      ),
    ).toBe(wrappedOnDisk);
  });

  it("matches and prunes the #304 paste-wrapped prompt shape when inner <pasted_content> tags were escaped by Claude Code", () => {
    const optimisticBody = [
      "Look at this wrapper:",
      '<pasted_content id="1234">',
      "quoted body",
      '</pasted_content id="1234">',
    ].join("\n");
    const prompt = {
      content: optimisticBody,
      sentAt: 10_000,
      agentKey: "ferris",
    };

    const rawOnDiskContent = [
      '<pasted_content id="5678">',
      "[Operator Prompt via FerroDeck — from lmcfarlin]",
      "",
      "Look at this wrapper:",
      '<\\pasted_content id="1234">',
      "quoted body",
      '<\\/pasted_content id="1234">',
      '</pasted_content id="5678">',
    ].join("\n");

    const hubNormalizedOnDiskContent = [
      "[Operator Prompt via FerroDeck — from lmcfarlin]",
      "",
      "Look at this wrapper:",
      '<pasted_content id="1234">',
      "quoted body",
      '</pasted_content id="1234">',
    ].join("\n");

    for (const contentOnDisk of [rawOnDiskContent, hubNormalizedOnDiskContent]) {
      const turnsWith304 = [
        ...diskTurns,
        turn({
          index: 304,
          role: "user",
          content: contentOnDisk,
          created_at: new Date(10_500).toISOString(),
        }),
      ];
      expect(
        preserveOptimisticTurn(turnsWith304, prompt, 15_000, "ferris", undefined, true),
      ).toBe(turnsWith304);
      expect(
        pruneOptimisticPrompts([prompt], turnsWith304, 15_000, "ferris", undefined, true),
      ).toHaveLength(0);
    }
  });

  it("matches an on-disk user prompt older than 10 turns and never duplicates it during busy-session keep-alive", () => {
    const sentAt = 20_000;
    const prompt = {
      content: "Run the full verification suite and report back.",
      sentAt,
      agentKey: "ferris",
    };
    const trailingTurns: TranscriptTurn[] = [];
    for (let i = 1; i <= 15; i += 1) {
      trailingTurns.push(
        turn({
          index: 100 + i,
          role: i % 2 === 0 ? "tool" : "assistant",
          content: `Step ${i} output`,
          created_at: new Date(sentAt + i * 1_000).toISOString(),
        }),
      );
    }
    const busyTranscript: TranscriptTurn[] = [
      ...diskTurns,
      turn({
        index: 100,
        role: "user",
        content: [
          '<pasted_content id="7777">',
          "[Operator Prompt via FerroDeck — from lmcfarlin]",
          "",
          "Run the full verification suite and report back.",
          '</pasted_content id="7777">',
        ].join("\n"),
        created_at: new Date(sentAt + 200).toISOString(),
      }),
      ...trailingTurns,
    ];

    const pastTtlWhileBusy = sentAt + OPTIMISTIC_PROMPT_TTL_MS + 30_000;
    expect(
      preserveOptimisticTurn(
        busyTranscript,
        prompt,
        pastTtlWhileBusy,
        "ferris",
        undefined,
        true,
      ),
    ).toBe(busyTranscript);
    expect(
      pruneOptimisticPrompts(
        [prompt],
        busyTranscript,
        pastTtlWhileBusy,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);
  });

  it("keeps still-pending optimistic prompts in sentAt order before later replies until they land on disk", () => {
    const turnsWithTimestamps: TranscriptTurn[] = [
      turn({
        index: 10,
        role: "assistant",
        content: "Initial reply",
        created_at: new Date(10_000).toISOString(),
      }),
      turn({
        index: 11,
        role: "assistant",
        content: "Later reply while agent is busy",
        created_at: new Date(30_000).toISOString(),
      }),
    ];

    const multiPending = [
      { content: "Second pending", sentAt: 25_000, agentKey: "ferris" },
      { content: "First pending", sentAt: 20_000, agentKey: "ferris" },
    ];

    const merged = preserveOptimisticTurn(
      turnsWithTimestamps,
      multiPending,
      35_000,
      "ferris",
      undefined,
      true,
    );

    expect(merged.map((t) => t.content)).toEqual([
      "Initial reply",
      "First pending",
      "Second pending",
      "Later reply while agent is busy",
    ]);
  });

  it("does not falsely drop a short or repeated optimistic prompt due to earlier-turn collisions outside the skew window, and appends pending prompts at the tail", () => {
    const turnsWithEarlierCollisions: TranscriptTurn[] = [
      turn({
        index: 1,
        role: "user",
        content: "Please say yes if the build succeeded.",
        created_at: new Date(10_000).toISOString(),
      }),
      turn({
        index: 2,
        role: "user",
        content: "yes",
        created_at: new Date(11_000).toISOString(),
      }),
      turn({
        index: 3,
        role: "assistant",
        content: "Running verification now.",
        tool_calls: [{ name: "run_command", arguments: { command: "cargo test" } }],
        created_at: new Date(54_000).toISOString(),
      }),
      turn({
        index: 4,
        role: "tool",
        content: "Created At: t\nCommand output: ok",
        created_at: new Date(56_000).toISOString(),
      }),
      turn({
        index: 5,
        role: "assistant",
        content: "Verification passed.",
        created_at: new Date(58_000).toISOString(),
      }),
    ];

    const shortPending = {
      content: "yes",
      sentAt: 60_000,
      agentKey: "ferris",
    };

    const merged = preserveOptimisticTurn(
      turnsWithEarlierCollisions,
      shortPending,
      62_000,
      "ferris",
      undefined,
      true,
    );

    expect(merged.map((t) => `${t.role}:${t.content}`)).toEqual([
      "user:Please say yes if the build succeeded.",
      "user:yes",
      "assistant:Running verification now.",
      "tool:Created At: t\nCommand output: ok",
      "assistant:Verification passed.",
      "user:yes",
    ]);
    expect(
      pruneOptimisticPrompts(
        [shortPending],
        turnsWithEarlierCollisions,
        62_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(1);
  });

  it("prunes merged queued prompts via normalized containment and tolerates browser-ahead clock skew", () => {
    const baseMs = 100_000;
    const firstQueued = {
      content: "First queued instruction.\nCheck module A.",
      sentAt: baseMs,
      agentKey: "ferris",
    };
    const secondQueued = {
      content: "Second queued instruction.\nCheck module B.",
      sentAt: baseMs + 1_000,
      agentKey: "ferris",
    };

    const mergedDiskTurns: TranscriptTurn[] = [
      turn({
        index: 1,
        role: "user",
        content: [
          '<pasted_content id="8888">',
          "[Operator Prompt via FerroDeck — from lmcfarlin]",
          "",
          "First queued instruction.\nCheck module A.",
          "",
          "Second queued instruction.\nCheck module B.",
          '</pasted_content id="8888">',
        ].join("\n"),
        created_at: new Date(baseMs + 1_500).toISOString(),
      }),
    ];

    expect(
      pruneOptimisticPrompts(
        [firstQueued, secondQueued],
        mergedDiskTurns,
        baseMs + 2_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);

    // Browser clock 5,000 ms ahead of the host clock that stamped the disk turn:
    const browserAheadPrompt = {
      content: "Sent from iPad with clock 5s ahead",
      sentAt: baseMs + 5_000,
      agentKey: "ferris",
    };
    const hostStampedTurns: TranscriptTurn[] = [
      turn({
        index: 2,
        role: "user",
        content: "Sent from iPad with clock 5s ahead",
        created_at: new Date(baseMs).toISOString(),
      }),
    ];

    expect(
      pruneOptimisticPrompts(
        [browserAheadPrompt],
        hostStampedTurns,
        baseMs + 6_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);

    expect(resolvePromptSentAtMs("2026-11-09T15:00:00.000Z", 123)).toBe(
      Date.parse("2026-11-09T15:00:00.000Z"),
    );
    expect(resolvePromptSentAtMs(undefined, 456)).toBe(456);
    expect(resolvePromptSentAtMs("not-a-timestamp", 789)).toBe(789);
  });

  it("keeps a repeated short prompt ('yes') sent within 30s visible when sentAtAnchored is true, while retaining the 30s fallback when unanchored", () => {
    const turnsWithFirstYes: TranscriptTurn[] = [
      turn({
        index: 1,
        role: "user",
        content: "yes",
        created_at: new Date(10_000).toISOString(),
      }),
      turn({
        index: 2,
        role: "assistant",
        content: "Shall I proceed to step 2?",
        created_at: new Date(15_000).toISOString(),
      }),
    ];

    const secondYesAnchored = {
      content: "yes",
      sentAt: 20_000,
      sentAtAnchored: true,
      agentKey: "ferris",
    };

    const preserved = preserveOptimisticTurn(
      turnsWithFirstYes,
      secondYesAnchored,
      21_000,
      "ferris",
      undefined,
      true,
    );
    expect(preserved.map((t) => `${t.role}:${t.content}`)).toEqual([
      "user:yes",
      "assistant:Shall I proceed to step 2?",
      "user:yes",
    ]);
    expect(
      pruneOptimisticPrompts(
        [secondYesAnchored],
        turnsWithFirstYes,
        21_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(1);

    // Once the second "yes" lands on disk at or after sentAt - 2_000, it is pruned:
    const turnsWithSecondYes: TranscriptTurn[] = [
      ...turnsWithFirstYes,
      turn({
        index: 3,
        role: "user",
        content: "yes",
        created_at: new Date(20_100).toISOString(),
      }),
    ];
    expect(
      preserveOptimisticTurn(
        turnsWithSecondYes,
        secondYesAnchored,
        21_000,
        "ferris",
        undefined,
        true,
      ),
    ).toBe(turnsWithSecondYes);
    expect(
      pruneOptimisticPrompts(
        [secondYesAnchored],
        turnsWithSecondYes,
        21_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);

    // Without sentAtAnchored (browser-clock fallback), the 30s skew window still matches the 10s-earlier turn:
    const unanchoredPrompt = {
      content: "yes",
      sentAt: 20_000,
      agentKey: "ferris",
    };
    expect(
      preserveOptimisticTurn(
        turnsWithFirstYes,
        unanchoredPrompt,
        21_000,
        "ferris",
        undefined,
        true,
      ),
    ).toBe(turnsWithFirstYes);
    expect(
      pruneOptimisticPrompts(
        [unanchoredPrompt],
        turnsWithFirstYes,
        21_000,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);
  });

  it("matches and prunes a slow-delivery turn under the 2s anchored window when sentAt is anchored to pre-dispatch accepted_at", () => {
    const preDispatchAcceptedIso = new Date(10_000).toISOString();
    const diskTurnCreatedIso = new Date(11_000).toISOString();
    const responseReceivedAtMs = 16_000;

    // Pre-dispatch accepted_at at t = 10_000, disk turn written during delivery at t = 11_000,
    // and HTTP delivery response arriving at t = 16_000 (5s after the disk turn was written):
    const anchoredPrompt = {
      content: "Deploy the hotfix",
      sentAt: resolvePromptSentAtMs(preDispatchAcceptedIso, responseReceivedAtMs),
      sentAtAnchored: true,
      agentKey: "ferris",
    };
    expect(anchoredPrompt.sentAt).toBe(10_000);

    const turnsAfterSlowDelivery: TranscriptTurn[] = [
      ...diskTurns,
      turn({
        index: 8,
        role: "user",
        content: "Deploy the hotfix",
        created_at: diskTurnCreatedIso,
      }),
    ];

    expect(
      preserveOptimisticTurn(
        turnsAfterSlowDelivery,
        anchoredPrompt,
        responseReceivedAtMs,
        "ferris",
        undefined,
        true,
      ),
    ).toBe(turnsAfterSlowDelivery);
    expect(
      pruneOptimisticPrompts(
        [anchoredPrompt],
        turnsAfterSlowDelivery,
        responseReceivedAtMs,
        "ferris",
        undefined,
        true,
      ),
    ).toHaveLength(0);
  });

  it("polls faster while the session is busy", () => {
    expect(transcriptPollIntervalMs(true)).toBe(2_000);
    expect(transcriptPollIntervalMs(false)).toBe(3_500);
  });
});

describe("roster unread badges", () => {
  const jarvisTurns: TranscriptTurn[] = [
    turn({ index: 1, content: "First status for the operator." }),
    turn({ index: 2, role: "wire:ferris", content: "Subject: ping\nAgent mail." }),
    turn({ index: 3, role: "tool", content: "Created At: t\ntool bytes" }),
    turn({ index: 4, content: "", thinking: "Quiet reasoning only." }),
    turn({ index: 5, content: "Created At: t\nCommand output: done" }),
  ];

  it("counts only user-directed assistant prose as unread", () => {
    expect(isUserDirectedAssistantTurn(jarvisTurns[0])).toBe(true);
    expect(isUserDirectedAssistantTurn(jarvisTurns[1])).toBe(false);
    expect(isUserDirectedAssistantTurn(jarvisTurns[2])).toBe(false);
    expect(isUserDirectedAssistantTurn(jarvisTurns[3])).toBe(false);
    expect(isUserDirectedAssistantTurn(jarvisTurns[4])).toBe(false);
    expect(countUnseenAssistantTurns(jarvisTurns, 0)).toBe(1);
    expect(countUnseenAssistantTurns(jarvisTurns, 1)).toBe(0);
    expect(countUnseenAssistantTurns(jarvisTurns, undefined)).toBe(0);
    expect(computeUnreadByAgent({ jarvis: jarvisTurns }, { jarvis: 0 })).toEqual({
      jarvis: 1,
    });
  });

  it("badges a background agent for new assistant prose and clears on select", async () => {
    window.localStorage.removeItem(LAST_SEEN_ASSISTANT_TURN_STORAGE_KEY);
    let jarvisStamp = "t1";
    let liveJarvisTurns = [...jarvisTurns];

    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      const json = (body: unknown) =>
        new Response(JSON.stringify(body), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      if (url.includes("/api/v1/auth/session")) {
        return json({
          authenticated: true,
          authority: { tier: "owner", login: "lmcfarlin" },
        });
      }
      if (url.includes("/api/v1/wire/messages")) return json({ messages: [] });
      if (url.includes("/sess-jarvis/transcript")) {
        return json({ session_id: "sess-jarvis", turns: liveJarvisTurns, is_busy: false, queue: [] });
      }
      if (url.includes("/transcript")) {
        return json({ session_id: "sess-ferris", turns: [], is_busy: false, queue: [] });
      }
      if (url.includes("/api/v1/agents/liveness")) return json({ liveness: [] });
      if (url.includes("/api/v1/agents")) return json({ agents: [], areas: [], routes: [] });
      if (url.includes("/api/v1/sessions")) {
        return json({
          sessions: [
            { id: "sess-jarvis", source: "route", adapter: "claude", persona: "jarvis", status: "active", updated_at: jarvisStamp },
            { id: "sess-ferris", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
          ],
        });
      }
      if (url.includes("/api/v1/worktrees")) return json({ worktrees: [] });
      if (url.includes("/api/v1/prs")) return json({ prs: [] });
      if (url.includes("/api/v1/workflows")) return json({ workflows: [] });
      if (url.includes("/api/v1/workflow-runs")) return json({ runs: [] });
      if (url.includes("/api/v1/architecture")) {
        return json({ model: null, likec4_dsl: null, conformance: null });
      }
      if (url.includes("/api/v1/stats")) {
        return json({
          attempts: 0,
          by_status: {},
          wall_clock_ms: 0,
          tokens_in: 0,
          tokens_out: 0,
          cost_usd_micros: 0,
          zero_cost_attempts: 0,
          by_adapter: {},
          regret_audit: [],
        });
      }
      return json({});
    });
    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const wsStub = {
      setToken: vi.fn(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      onStatusChange: () => () => {},
      subscribe: () => () => {},
    } as unknown as HubWsClient;

    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);

    // First observation establishes the baseline: history never badges.
    await waitFor(() => {
      expect(
        fetchImpl.mock.calls.some(([input]) =>
          String(input).includes("/sess-jarvis/transcript"),
        ),
      ).toBe(true);
    });
    expect(screen.queryByTestId("unread-badge-jarvis")).toBeNull();

    // A new user-directed assistant turn lands on disk for jarvis.
    liveJarvisTurns = [
      ...liveJarvisTurns,
      turn({ index: 6, content: "New results are ready for the operator." }),
    ];
    jarvisStamp = "t2";
    fireEvent.click(screen.getByRole("button", { name: /^Refresh$/i }));

    expect(await screen.findByTestId("unread-badge-jarvis")).toHaveTextContent("1");

    fireEvent.click(screen.getByTestId("agent-row-jarvis"));

    await waitFor(() => {
      expect(screen.queryByTestId("unread-badge-jarvis")).toBeNull();
    });
    expect(
      window.localStorage.getItem(LAST_SEEN_ASSISTANT_TURN_STORAGE_KEY),
    ).toContain('\"jarvis\":6');

    unmount();
  });
});

describe("App theme toggle", () => {
  it("switches document theme between dark and light via Settings Accessibility tab and persists it", async () => {
    window.localStorage.removeItem(THEME_STORAGE_KEY);
    window.localStorage.removeItem("ferrodeck.theme");
    document.documentElement.removeAttribute("data-theme");

    const fetchImpl = vi.fn(async () =>
      new Response(JSON.stringify({}), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const wsStub = {
      setToken: vi.fn(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      onStatusChange: () => () => {},
      subscribe: () => () => {},
    } as unknown as HubWsClient;

    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);

    const settingsBtn = await screen.findByTestId("settings-modal-btn");
    expect(document.documentElement.dataset.theme).toBe("dark");
    // Applying the system-derived default must not persist it.
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBeNull();

    fireEvent.click(settingsBtn);
    fireEvent.click(screen.getByTestId("settings-tab-accessibility"));

    fireEvent.click(screen.getByTestId("theme-mode-light"));
    expect(document.documentElement.dataset.theme).toBe("light");
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe("light");

    fireEvent.click(screen.getByTestId("theme-mode-dark"));
    expect(document.documentElement.dataset.theme).toBe("dark");
    expect(window.localStorage.getItem(THEME_STORAGE_KEY)).toBe("dark");

    unmount();
  });
});

describe("Agent switch transcript isolation", () => {
  it("immediately clears/swaps previous agent turns on switch and ignores stale in-flight poll responses", async () => {
    let resolvePendingFerrisPoll = null as ((res: Response) => void) | null;
    let resolvePendingJarvisFetch = null as ((res: Response) => void) | null;
    let holdFerrisPoll = false;
    let holdJarvisFetch = false;

    const fetchImpl = vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      const json = (body: unknown) =>
        Promise.resolve(
          new Response(JSON.stringify(body), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );

      if (url.includes("/api/v1/auth/session")) {
        return json({
          authenticated: true,
          authority: { tier: "owner", login: "lmcfarlin" },
        });
      }
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) {
        return json({
          sessions: [
            {
              id: "sess-ferris",
              source: "route",
              adapter: "claude",
              persona: "ferris",
              status: "active",
              updated_at: "t1",
            },
            {
              id: "sess-jarvis",
              source: "route",
              adapter: "claude",
              persona: "jarvis",
              status: "active",
              updated_at: "t1",
            },
          ],
        });
      }
      if (url.includes("/sess-ferris/transcript") || url.includes("/ferris/transcript")) {
        if (!holdFerrisPoll) {
          return json({
            session_id: "sess-ferris",
            turns: [
              turn({
                index: 1,
                role: "assistant",
                content: "Ferris initial message that must disappear on switch.",
              }),
            ],
            is_busy: false,
            queue: [],
          });
        }
        return new Promise<Response>((resolve) => {
          resolvePendingFerrisPoll = resolve;
        });
      }
      if (url.includes("/sess-jarvis/transcript") || url.includes("/jarvis/transcript")) {
        if (!holdJarvisFetch) {
          return json({
            session_id: "sess-jarvis",
            turns: [],
            is_busy: false,
            queue: [],
          });
        }
        return new Promise<Response>((resolve) => {
          resolvePendingJarvisFetch = resolve;
        });
      }
      return json({});
    });

    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const wsStub = {
      setToken: vi.fn(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      onStatusChange: () => () => {},
      subscribe: () => () => {},
    } as unknown as HubWsClient;

    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);

    // Wait for Ferris's initial message and Refresh button to render
    expect(
      await screen.findByText(/Ferris initial message that must disappear on switch\./),
    ).toBeInTheDocument();
    const refreshBtn = await screen.findByRole("button", { name: /^Refresh$/i });

    // Hold subsequent Ferris poll and Jarvis fetch
    holdFerrisPoll = true;
    holdJarvisFetch = true;

    // Trigger a Refresh while on Ferris (starts an in-flight Ferris poll)
    fireEvent.click(refreshBtn);
    await waitFor(() => {
      expect(resolvePendingFerrisPoll).not.toBeNull();
    });

    // Switch to Jarvis while Jarvis's transcript fetch and Ferris's poll are still pending
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));

    // Immediately upon switching to Jarvis, Ferris's message is no longer visible
    expect(
      screen.queryByText(/Ferris initial message that must disappear on switch\./),
    ).toBeNull();

    // Now resolve the stale in-flight Ferris poll — it must NOT overwrite Jarvis's view
    if (resolvePendingFerrisPoll) {
      resolvePendingFerrisPoll(
        new Response(
          JSON.stringify({
            session_id: "sess-ferris",
            turns: [
              turn({
                index: 2,
                role: "assistant",
                content: "Stale Ferris poll turn that must not leak into Jarvis.",
              }),
            ],
            is_busy: false,
            queue: [],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        ),
      );
    }

    // Resolve Jarvis's transcript fetch
    await waitFor(() => {
      expect(resolvePendingJarvisFetch).not.toBeNull();
    });
    resolvePendingJarvisFetch!(
      new Response(
        JSON.stringify({
          session_id: "sess-jarvis",
          turns: [
            turn({
              index: 1,
              role: "assistant",
              content: "Jarvis lab manager transcript turn.",
            }),
          ],
          is_busy: false,
          queue: [],
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      ),
    );

    expect(
      await screen.findByText(/Jarvis lab manager transcript turn\./),
    ).toBeInTheDocument();
    expect(
      screen.queryByText(/Stale Ferris poll turn that must not leak into Jarvis\./),
    ).toBeNull();

    unmount();
  });

  it("resolves handleSendPrompt and clears Sending... state immediately without waiting for slow post-send session/transcript refresh", async () => {
    let holdRefresh = false;
    let resolvePendingSessionsRefresh = null as ((res: Response) => void) | null;
    let resolvePendingBgTranscript = null as ((res: Response) => void) | null;

    const fetchImpl = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const json = (body: unknown) =>
        Promise.resolve(
          new Response(JSON.stringify(body), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );

      if (url.includes("/api/v1/auth/session")) {
        return json({
          authenticated: true,
          authority: { tier: "owner", login: "lmcfarlin" },
        });
      }
      if (url.includes("/prompt") && init?.method === "POST") {
        return json({
          status: "sent",
          delivered: true,
          queued: false,
          is_busy: true,
          effective_body: "Fast operator prompt",
        });
      }
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) {
        if (holdRefresh) {
          return new Promise<Response>((resolve) => {
            resolvePendingSessionsRefresh = resolve;
          });
        }
        return json({
          sessions: [
            {
              id: "sess-ferris",
              source: "route",
              adapter: "claude",
              persona: "ferris",
              status: "active",
              updated_at: "t1",
            },
            {
              id: "sess-jarvis",
              source: "route",
              adapter: "claude",
              persona: "jarvis",
              status: "active",
              updated_at: "t1",
            },
          ],
        });
      }
      if (url.includes("/sess-jarvis/transcript")) {
        if (holdRefresh) {
          return new Promise<Response>((resolve) => {
            resolvePendingBgTranscript = resolve;
          });
        }
        return json({
          session_id: "sess-jarvis",
          turns: [],
          is_busy: false,
          queue: [],
        });
      }
      if (url.includes("/transcript")) {
        return json({
          session_id: "sess-ferris",
          turns: [],
          is_busy: false,
          queue: [],
        });
      }
      return json({});
    });

    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const wsStub = {
      setToken: vi.fn(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      onStatusChange: () => () => {},
      subscribe: () => () => {},
    } as unknown as HubWsClient;

    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);

    const textarea = (await screen.findByPlaceholderText(
      /Send a message to Ferris/i,
    )) as HTMLTextAreaElement;
    const sendBtn = screen.getByTestId("send-prompt-btn");

    // Hold post-send /api/v1/sessions and background transcript refresh calls
    holdRefresh = true;

    fireEvent.change(textarea, { target: { value: "Fast operator prompt" } });
    fireEvent.click(sendBtn);

    // Even while the post-send refresh is still pending, Sending... clears immediately,
    // the textarea resets to empty, and the optimistic turn renders right away
    await waitFor(() => {
      expect(textarea.value).toBe("");
      expect(sendBtn).toHaveTextContent("Send Message");
    });
    expect(screen.getAllByText("Fast operator prompt").length).toBeGreaterThan(0);
    expect(resolvePendingSessionsRefresh).not.toBeNull();

    // Clean up pending promises
    resolvePendingSessionsRefresh?.(
      new Response(JSON.stringify({ sessions: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );
    resolvePendingBgTranscript?.(
      new Response(JSON.stringify({ session_id: "sess-jarvis", turns: [] }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    );

    unmount();
  });

  it("refreshes the implicitly active session rather than its persona after a different session event", async () => {
    let sessionListener: ((frame: unknown) => void) | null = null;
    const transcriptTargets: string[] = [];
    const fetchImpl = vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      const json = (body: unknown) => Promise.resolve(new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } }));
      if (url.includes("/api/v1/auth/session")) return json({ authenticated: true, authority: { tier: "owner", login: "lmcfarlin" } });
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) return json({ sessions: [
        { id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
        { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      ] });
      if (url.includes("/transcript")) {
        transcriptTargets.push(url);
        const isB = url.includes("session-b");
        return json({ session_id: isB ? "session-b" : "session-a", turns: [turn({ index: 0, content: isB ? "Correct session B" : "Wrong session A" })], queue: [] });
      }
      return json({});
    });
    const wsStub = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: (topic: string, cb: (frame: unknown) => void) => { if (topic === "session") sessionListener = cb; return () => {}; } } as unknown as HubWsClient;
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);
    await waitFor(() => expect(transcriptTargets.some((url) => url.includes("session-b"))).toBe(true));
    await screen.findByText("Correct session B");
    const before = transcriptTargets.length;
    act(() => sessionListener?.({ type: "event", topic: "session", event: "prompt_sent", data: { session_id: "session-a", persona: "ferris", effective_body: "A message" } }));
    await waitFor(() => expect(transcriptTargets.length).toBeGreaterThan(before));
    await waitFor(() => expect(screen.getByText("Correct session B")).toBeInTheDocument());
    expect(screen.queryByText("Wrong session A")).toBeNull();
    expect(transcriptTargets.slice(before).some((url) => url.includes("/ferris/transcript"))).toBe(false);
    unmount();
  });

  it("does not apply an implicit session's late send response to its successor", async () => {
    let sessionListener: ((frame: unknown) => void) | null = null;
    let firstId = "session-a";
    let finishSend!: (response: Response) => void;
    const sendResponse = new Promise<Response>((resolve) => { finishSend = resolve; });
    const fetchImpl = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const json = (body: unknown) => Promise.resolve(new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } }));
      if (url.includes("/api/v1/auth/session")) return json({ authenticated: true, authority: { tier: "owner", login: "lmcfarlin" } });
      if (url.includes("/prompt") && init?.method === "POST") return sendResponse;
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) return json({ sessions: [
        { id: firstId, source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
        { id: firstId === "session-a" ? "session-b" : "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      ] });
      if (url.includes("/transcript")) return json({ session_id: firstId, turns: [turn({ index: 0, content: firstId === "session-a" ? "Session A ready" : "Session B ready" })], queue: [], is_busy: false });
      return json({});
    });
    const wsStub = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: (topic: string, cb: (frame: unknown) => void) => { if (topic === "session") sessionListener = cb; return () => {}; } } as unknown as HubWsClient;
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);
    await screen.findByText("Session A ready");
    fireEvent.change(screen.getByPlaceholderText(/Send a message/i), { target: { value: "A only" } });
    fireEvent.click(screen.getByRole("button", { name: /^Send Message$/i }));
    await waitFor(() => expect(fetchImpl.mock.calls.some(([url, init]) => String(url).includes("/prompt") && init?.method === "POST")).toBe(true));
    firstId = "session-b";
    act(() => sessionListener?.({ type: "event", topic: "session", event: "updated", data: {} }));
    await waitFor(() => expect((screen.getByTestId("session-selector") as HTMLSelectElement).value).toBe("session-b"));
    await act(async () => { finishSend(new Response(JSON.stringify({ status: "sent", delivered: true, effective_body: "A only", queue: [{ id: "a-queue", prompt: "A queue" }], is_busy: true }), { status: 200, headers: { "Content-Type": "application/json" } })); await sendResponse; });
    expect(screen.queryByText("A only")).toBeNull();
    expect(screen.queryByText("A queue")).toBeNull();
    unmount();
  });

  it.each([false, true])("does not apply another session's prompt receipt in App (queued=%s)", async (queued) => {
    const target = queued ? "app-queued-receipt-session" : "app-composer-receipt-session";
    window.localStorage.setItem(ALWAYS_SEND_NOW_STORAGE_KEY, "true");
    const item = { id: "app-receipt-row", session_id: target, prompt: "Original App queue", by: "owner", created_at: "now" };
    const queue = queued ? [item] : [];
    const json = (body: unknown) => new Response(JSON.stringify(body), { headers: { "Content-Type": "application/json" } });
    const apiClient = new HubApiClient({ fetchImpl: async (input) => {
      const url = String(input);
      if (url.includes("/api/v1/auth/session")) return json({ authenticated: true, authority: { tier: "owner", login: "owner" } });
      if (url.includes("/transcript")) return json({ session_id: target, turns: [turn({ index: 0, content: "App receipt fixture ready" })], queue });
      if (url.includes("/queue")) return json({ session_id: target, queue, is_busy: false });
      if (url.includes("/api/v1/sessions")) return json({ sessions: [
        { id: target, source: "route", adapter: "codex", persona: "ferris", status: "active", updated_at: "t1" },
      ] });
      return json({});
    } });
    const receipt: PromptResponse = {
      session_id: "other-app-session", delivered: true, delivery_stage: "transport_accepted",
      effective_body: "App foreign receipt turn", is_busy: true,
      queue: [{ ...item, id: "other-app-row", prompt: "App foreign receipt queue" }],
    };
    const submit = queued
      ? vi.spyOn(apiClient, "sendQueuedPromptNow").mockResolvedValue(receipt)
      : vi.spyOn(apiClient, "sendSessionPrompt").mockResolvedValue(receipt);
    const wsStub = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: () => () => {} } as unknown as HubWsClient;
    render(<App apiClient={apiClient} wsClient={wsStub} />);
    await screen.findByText("App receipt fixture ready");
    if (queued) {
      fireEvent.click(await screen.findByTestId(`queued-send-now-${item.id}`));
    } else {
      fireEvent.change(screen.getByPlaceholderText(/Send a message/i), { target: { value: "App submitted text" } });
      fireEvent.click(screen.getByRole("button", { name: /^Send Message$/i }));
    }
    await waitFor(() => expect(screen.getAllByText(/Delivery unconfirmed/).length).toBeGreaterThan(0));
    expect(submit).toHaveBeenCalledOnce();
    expect(screen.queryByText("App foreign receipt turn")).toBeNull();
    expect(screen.queryByText("App foreign receipt queue")).toBeNull();
    window.localStorage.removeItem(ALWAYS_SEND_NOW_STORAGE_KEY);
  });

  it("does not apply a late initial transcript after the implicit session changes", async () => {
    let sessionListener: ((frame: unknown) => void) | null = null;
    let current = "session-a";
    let releaseInitial!: (response: Response) => void;
    const initialResponse = new Promise<Response>((resolve) => { releaseInitial = resolve; });
    let held = false;
    const response = (body: unknown) => new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
    const fetchImpl = vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/api/v1/auth/session")) return Promise.resolve(response({ authenticated: true, authority: { tier: "owner", login: "lmcfarlin" } }));
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) return Promise.resolve(response({ sessions: [
        { id: current, source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
        { id: current === "session-a" ? "session-b" : "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      ] }));
      if (url.includes("/session-a/transcript") && !held) { held = true; return initialResponse; }
      if (url.includes("/transcript")) {
        const isB = url.includes("session-b");
        return Promise.resolve(response({ session_id: isB ? "session-b" : "session-a", turns: [turn({ index: 0, content: isB ? "Session B initial" : "Session A interim" })], queue: [], is_busy: false }));
      }
      return Promise.resolve(response({}));
    });
    const wsStub = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: (topic: string, cb: (frame: unknown) => void) => { if (topic === "session") sessionListener = cb; return () => {}; } } as unknown as HubWsClient;
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);
    await waitFor(() => expect(held).toBe(true));
    current = "session-b";
    act(() => sessionListener?.({ type: "event", topic: "session", event: "updated", data: {} }));
    await screen.findByText("Session B initial");
    await act(async () => {
      releaseInitial(response({ session_id: "session-a", turns: [turn({ index: 0, content: "Stale initial A" })], queue: [{ id: "old", prompt: "Stale A queue" }], is_busy: true }));
      await initialResponse;
    });
    expect(screen.getByText("Session B initial")).toBeInTheDocument();
    expect(screen.queryByText("Stale initial A")).toBeNull();
    expect(screen.queryByText("Stale A queue")).toBeNull();
    unmount();
  });

  it("rejects an older initial transcript after an explicitly refreshed read", async () => {
    let releaseInitial!: (response: Response) => void;
    const initialResponse = new Promise<Response>((resolve) => { releaseInitial = resolve; });
    let held = false;
    let concreteReads = 0;
    let sessionListener: ((frame: unknown) => void) | undefined;
    const response = (body: unknown) => new Response(JSON.stringify(body), { status: 200, headers: { "Content-Type": "application/json" } });
    const fetchImpl = vi.fn((input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/api/v1/auth/session")) return Promise.resolve(response({ authenticated: true, authority: { tier: "owner", login: "lmcfarlin" } }));
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) return Promise.resolve(response({ sessions: [
        { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      ] }));
      if (url.includes("/session-a/transcript")) { concreteReads++; if (!held) { held = true; return initialResponse; } return Promise.resolve(response({ session_id: "session-a", turns: [turn({ index: 0, content: "Newer initial observation" })], queue: [], is_busy: false })); }
      if (url.includes("/transcript")) return Promise.resolve(response({ session_id: "session-a", turns: [], queue: [], is_busy: false }));
      return Promise.resolve(response({}));
    });
    const wsStub = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: (topic: string, callback: (frame: unknown) => void) => { if (topic === "session") sessionListener = callback; return () => {}; } } as unknown as HubWsClient;
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);
    await waitFor(() => expect(held).toBe(true));
    act(() => sessionListener?.({ type: "event", topic: "session", event: "updated", data: {} }));
    await screen.findByText("Newer initial observation");
    expect(concreteReads).toBe(2);
    await act(async () => {
      releaseInitial(response({ session_id: "session-a", turns: [turn({ index: 0, content: "Legitimate initial A" })], queue: [], is_busy: false }));
      await initialResponse;
    });
    expect(screen.queryByText("Legitimate initial A")).toBeNull();
    unmount();
  });

  it("applies a refused queued response through the App callback before surfacing its error", async () => {
    const item = { id: "refused-app-q", session_id: "refused-app-session", prompt: "held App prompt", by: "owner", created_at: "now" };
    let refused = false;
    const heldItem = { ...item, delivery_state: "refused", delivery_error: "App receiver refused" };
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const json = (body: unknown) => new Response(JSON.stringify(body), { status: 200 });
      if (url.includes("/auth/session")) return json({ authenticated: true, authority: { tier: "owner", login: "lmcfarlin" } });
      if (url.includes("/queue/refused-app-q/send") && init?.method === "POST") {
        refused = true;
        return json({ delivered: false, delivery_stage: "refused", delivery_error: "App receiver refused", effective_body: item.prompt,
          queue: [heldItem], is_busy: false });
      }
      if (url.includes("/sessions") && !url.includes("/transcript")) return json({ sessions: [{
        id: item.session_id, source: "route", adapter: "codex", persona: "ferris", status: "active", updated_at: "t1",
      }] });
      if (url.includes("/transcript")) return json({ session_id: item.session_id, turns: [], queue: [refused ? heldItem : item], is_busy: !refused });
      return json({});
    });
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as typeof fetch });
    const wsClient = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: () => () => {} } as unknown as HubWsClient;
    const view = render(<App apiClient={apiClient} wsClient={wsClient} />);
    fireEvent.click(await screen.findByTestId("queued-send-now-refused-app-q"));
    expect(await screen.findByText(/Delivery refused/)).toBeInTheDocument();
    expect(screen.getByTestId("queued-send-now-refused-app-q")).toBeDisabled();
    expect(screen.getByTestId("queued-edit-refused-app-q")).toBeDisabled();
    expect(screen.getByTestId("queued-cancel-refused-app-q")).toBeEnabled();
    expect(screen.getByRole("alert")).toHaveTextContent("App receiver refused");
    expect(screen.getByText("Idle")).toBeInTheDocument();
    expect(screen.queryByTestId("turn-card-0")).toBeNull();
    view.unmount();
  });

  it("preserves multiple outbound prompts across polls and keeps prompt_sent WebSocket / queued prompts visible while in FerroWire transit", async () => {
    const now = Date.now();
    const baseTurns: TranscriptTurn[] = [
      turn({ index: 0, role: "assistant", content: "Initial greeting" }),
    ];
    const multiOptimistic = [
      { content: "First outbound prompt", sentAt: now - 2000, agentKey: "ferris" },
      { content: "Second outbound prompt", sentAt: now - 1000, agentKey: "ferris" },
    ];

    const preservedBoth = preserveOptimisticTurn(
      baseTurns,
      multiOptimistic,
      now,
      "ferris",
    );
    expect(preservedBoth.map((t) => t.content)).toEqual([
      "Initial greeting",
      "First outbound prompt",
      "Second outbound prompt",
    ]);

    // When the first prompt flushes to disk, only the second remains appended optimistically
    const afterFirstFlush = preserveOptimisticTurn(
      [
        ...baseTurns,
        turn({ index: 1, role: "user", content: "First outbound prompt" }),
      ],
      multiOptimistic,
      now,
      "ferris",
    );
    expect(afterFirstFlush.map((t) => t.content)).toEqual([
      "Initial greeting",
      "First outbound prompt",
      "Second outbound prompt",
    ]);

    // Verify prompt_sent WebSocket event and handleSendQueuedNow keep outbound prompts visible across transcript refreshes
    let sessionListener: ((frame: unknown) => void) | null = null;
    const fetchImpl = vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      const json = (body: unknown) =>
        Promise.resolve(
          new Response(JSON.stringify(body), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );

      if (url.includes("/api/v1/auth/session")) {
        return json({
          authenticated: true,
          authority: { tier: "owner", login: "lmcfarlin" },
        });
      }
      if (url.includes("/queue/q-1/send") && init?.method === "POST") {
        return json({
          status: "sent",
          delivered: true,
          prompt: "Force-sent queued prompt",
          effective_body: "Force-sent queued prompt",
          queue: [],
          is_busy: true,
        });
      }
      if (url.includes("/api/v1/sessions") && !url.includes("/transcript")) {
        return json({
          sessions: [
            {
              id: "sess-ferris",
              source: "route",
              adapter: "claude",
              persona: "ferris",
              status: "active",
              updated_at: "t1",
            },
          ],
        });
      }
      if (url.includes("/transcript")) {
        // Disk JSONL has NOT yet flushed the outbound prompts
        return json({
          session_id: "sess-ferris",
          turns: [
            turn({
              index: 0,
              role: "assistant",
              content: "Waiting for operator instructions.",
            }),
          ],
          is_busy: false,
          queue: [
            {
              id: "q-1",
              session_id: "sess-ferris",
              prompt: "Force-sent queued prompt",
              created_at: new Date().toISOString(),
            },
          ],
        });
      }
      return json({});
    });

    const apiClient = new HubApiClient({
      fetchImpl: fetchImpl as unknown as typeof fetch,
    });
    const wsStub = {
      setToken: vi.fn(),
      connect: vi.fn(),
      disconnect: vi.fn(),
      onStatusChange: () => () => {},
      subscribe: (topic: string, cb: (frame: unknown) => void) => {
        if (topic === "session") {
          sessionListener = cb;
        }
        return () => {};
      },
    } as unknown as HubWsClient;

    const { unmount } = render(<App apiClient={apiClient} wsClient={wsStub} />);

    expect(
      await screen.findByText(/Waiting for operator instructions\./),
    ).toBeInTheDocument();

    // Another session of the same persona must not affect the active session.
    act(() => {
      sessionListener?.({ type: "event", topic: "session", event: "prompt_sent", data: {
        session_id: "sess-ferris-other", persona: "ferris", effective_body: "Other session secret", is_busy: true,
        queue: [{ id: "other-session-queue", session_id: "sess-ferris-other", prompt: "Wrong queue", created_at: new Date().toISOString() }],
      }});
    });
    expect(screen.queryByText("Other session secret")).toBeNull();
    expect(screen.queryByText("Wrong queue")).toBeNull();

    // A failed push is broadcast too; it must not become a sent transcript turn.
    act(() => {
      sessionListener?.({
        type: "event",
        topic: "session",
        event: "prompt_sent",
        data: {
          session_id: "sess-ferris",
          persona: "ferris",
          effective_body: "Failed delivery must not appear as sent",
          delivered: false,
        },
      });
    });
    expect(screen.queryByText("Failed delivery must not appear as sent")).toBeNull();

    // Emit a prompt_sent WebSocket event (e.g. auto-drained queued prompt)
    act(() => {
      sessionListener?.({
        type: "event",
        topic: "session",
        event: "prompt_sent",
        data: {
          session_id: "sess-ferris",
          persona: "ferris",
          effective_body: "Auto-drained queue prompt via WS",
          delivered: true,
        },
      });
    });

    expect(
      (await screen.findAllByText("Auto-drained queue prompt via WS")).length,
    ).toBeGreaterThan(0);

    // Force-send a queued prompt via Send Now button — both prompts stay visible even after refreshSessionsAndTranscript runs against the un-flushed disk transcript
    const sendNowBtn = await screen.findByTestId("queued-send-now-q-1");
    fireEvent.click(sendNowBtn);

    await waitFor(() => {
      expect(
        screen.getAllByText("Force-sent queued prompt").length,
      ).toBeGreaterThan(1);
      expect(
        screen.getAllByText("Auto-drained queue prompt via WS").length,
      ).toBeGreaterThan(0);
    });

    unmount();
  });

  it("sets flexShrink: 0 on TurnCard and EncapsulatedWorkBlock root articles so chat entries never get squished or cut off", () => {
    render(
      <ChatPane
        agentName="ferris"
        agentDisplayName="Ferris"
        agentRole="lead"
        agentProject="FerroLoop"
        adapter="claude"
        model="claude-opus-4-6"
        sessionId="sess-ferris"
        turns={[
          turn({
            index: 0,
            role: "user",
            content: "Run a quick check.",
          }),
          turn({
            index: 1,
            role: "assistant",
            content: "",
            thinking: "Checking workspace status...",
            tool_calls: [{ name: "run_command", arguments: '{"cmd":"git status"}' }],
          }),
          turn({
            index: 2,
            role: "assistant",
            content: "Workspace is clean.",
          }),
        ]}
        isBusy={false}
        queue={[]}
        loading={false}
        wsConnected={true}
        onRefresh={() => {}}
        onSendPrompt={async () => ({ status: "ok" })}
      />,
    );

    const userCard = screen.getByTestId("turn-card-0");
    const workBlock = screen.getByTestId("encapsulated-work-block");
    const assistantCard = screen.getByTestId("turn-card-2");

    expect(userCard.style.flexShrink).toBe("0");
    expect(workBlock.style.flexShrink).toBe("0");
    expect(assistantCard.style.flexShrink).toBe("0");
  });
});

describe("App Wire snapshot ownership", () => {
  const json = (body: unknown, status = 200) => new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
  const wireItem = (subject: string) => {
    const id = `wire-fixture-${subject.toLowerCase().replace(/[^a-z0-9]+/g, "-")}`;
    return {
      message: { id, thread_id: id, sender_name: "jarvis", to: "ferris", kind: "mail",
        urgency: "normal", durable: true, subject, body: "Fixture mail", created_at: "2026-12-07T06:00:00Z" },
      receipt: { message_id: id, recipient_id: "urn:fl:agent:ferris", recipient_name: "ferris",
        status: "delivered", attempts: 1, updated_at: "2026-12-07T06:00:00Z", acked_at: null },
    };
  };
  const authority = { tier: "owner", login: "owner" };
  const selectedAgent = TEST_WORKSPACE_AGENTS.find((agent) => agent.name_key === "ferris")!;

  function harness(authenticated = true, pairResponse = async () => json({ authenticated: true, authority })) {
    let wireResponse = async () => json({ messages: [] });
    let rosterResponse = async () => json({ agents: TEST_WORKSPACE_AGENTS });
    const sockets: WebSocket[] = [];
    const ws = new HubWsClient({
      autoReconnect: false,
      webSocketFactory: () => {
        const socket = { readyState: WebSocket.OPEN, close: vi.fn(), send: vi.fn() } as unknown as WebSocket;
        sockets.push(socket);
        return socket;
      },
    });
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = new URL(String(input), window.location.href).pathname;
      if (path === "/api/v1/auth/session") return json({ authenticated, ...(authenticated ? { authority } : {}) });
      if (path === "/api/v1/auth/pair") return pairResponse();
      if (path === "/api/v1/agents") return rosterResponse();
      if (path === "/api/v1/wire/messages") return wireResponse();
      if (path === "/api/v1/wire/status") return json({ daemon: "active", dispatch_diagnostics: null, pending_recipients: [] });
      if (path.endsWith("/transcript")) return json({ session_id: "session-a", turns: [], queue: [], is_busy: false });
      return json({});
    });
    const api = new HubApiClient({ fetchImpl: fetchImpl as typeof fetch });
    const view = render(<App apiClient={api} wsClient={ws} />);
    const socket = () => sockets[sockets.length - 1];
    return {
      ...view,
      wireCalls: () => fetchImpl.mock.calls.filter(([input]) => String(input).endsWith("/api/v1/wire/messages")),
      wireStatusCalls: () => fetchImpl.mock.calls.filter(([input]) => String(input).endsWith("/api/v1/wire/status")),
      setWireResponse: (next: typeof wireResponse) => { wireResponse = next; },
      setRosterResponse: (next: typeof rosterResponse) => { rosterResponse = next; },
      open: () => act(() => socket().onopen?.(new Event("open"))),
      reopen: () => act(() => {
        socket().onclose?.(new CloseEvent("close"));
        ws.connect();
        socket().onopen?.(new Event("open"));
      }),
      wireFrame: () => act(() => socket().onmessage?.(new MessageEvent("message", {
        data: JSON.stringify({ channel: "wire", event: "wire.message" }),
      }))),
    };
  }

  const openWire = async () => {
    fireEvent.click(await screen.findByTestId("agent-row-ferris"));
    fireEvent.click(screen.getByTestId("split-view-toggle"));
    fireEvent.click(screen.getByTestId("right-panel-tab-mail"));
  };

  const pairWithCode = () => {
    fireEvent.click(screen.getByTestId("settings-modal-btn"));
    fireEvent.click(screen.getByTestId("settings-tab-auth"));
    fireEvent.click(screen.getByTestId("settings-open-pairing-btn"));
    fireEvent.change(screen.getByLabelText("1-Hour Pairing Code"), { target: { value: "fixture-code" } });
    fireEvent.click(screen.getByRole("button", { name: "Pair with Code" }));
  };

  it("requests exactly one authenticated inbox snapshot on a socket reopen", async () => {
    const h = harness();
    await openWire();
    h.open();
    expect(h.wireCalls()).toHaveLength(1);
    expect(h.wireStatusCalls()).toHaveLength(1);
    h.setWireResponse(async () => json({ messages: [wireItem("Mail delivered offline")] }));
    h.reopen();
    expect(await screen.findByText("Mail delivered offline")).toBeInTheDocument();
    h.open();
    expect(h.wireCalls()).toHaveLength(2);
    expect(h.wireStatusCalls()).toHaveLength(2);
    expect(h.wireCalls()[1][1]?.cache).toBe("no-store");
  });

  it("does not refresh the inbox on an unauthenticated socket reopen", async () => {
    const h = harness(false);
    await screen.findByRole("dialog", { name: "Pair with FerroLoop Hub" });
    await waitFor(() => expect(h.wireCalls()).toHaveLength(1));
    h.open();
    h.reopen();
    expect(h.wireCalls()).toHaveLength(1);
  });

  it("ignores old roster and inbox results across cookie-based re-pairing", async () => {
    const pairing = deferred<Response>();
    const pairResponse = vi.fn(() => pairing.promise);
    const h = harness(true, pairResponse);
    await openWire();
    h.open();
    const oldRoster = deferred<Response>();
    const oldInbox = deferred<Response>();
    h.setRosterResponse(() => oldRoster.promise);
    h.setWireResponse(() => oldInbox.promise);
    h.wireFrame();
    expect(h.wireCalls()).toHaveLength(2);

    const newAgent = TEST_WORKSPACE_AGENTS.find((agent) => agent.name_key === "kayla")!;
    h.setRosterResponse(async () => json({ agents: [selectedAgent, newAgent] }));
    h.setWireResponse(async () => json({ messages: [wireItem("New owner's inbox")] }));
    pairWithCode();
    await waitFor(() => expect(pairResponse).toHaveBeenCalledOnce());
    h.reopen();
    h.wireFrame();
    expect(h.wireCalls()).toHaveLength(2);
    await act(async () => {
      pairing.resolve(json({ authenticated: true, authority }));
      await pairing.promise;
    });
    await screen.findByText("New owner's inbox");
    expect(screen.getByTestId("agent-row-kayla")).toBeInTheDocument();
    expect(screen.queryByTestId("agent-row-felicia")).toBeNull();
    h.open();
    expect(h.wireCalls()).toHaveLength(3);

    await act(async () => {
      oldRoster.resolve(json({ agents: TEST_WORKSPACE_AGENTS }));
      oldInbox.resolve(json({ messages: [wireItem("Old owner's inbox")] }));
      await Promise.all([oldRoster.promise, oldInbox.promise]);
    });
    expect(screen.getByText("New owner's inbox")).toBeInTheDocument();
    expect(screen.queryByText("Old owner's inbox")).toBeNull();
    expect(screen.queryByTestId("agent-row-felicia")).toBeNull();

    h.setWireResponse(async () => json({ messages: [wireItem("Mail after re-pairing")] }));
    h.reopen();
    await screen.findByText("Mail after re-pairing");
    expect(h.wireCalls()).toHaveLength(4);
  });

  it("refreshes a confirmed inbox once when a pair rejects after a socket reconnect", async () => {
    const pairing = deferred<Response>();
    const pairResponse = vi.fn(() => pairing.promise);
    const h = harness(true, pairResponse);
    await openWire();
    h.open();
    h.setWireResponse(async () => json({ messages: [wireItem("Confirmed inbox")] }));
    h.wireFrame();
    await screen.findByText("Confirmed inbox");
    pairWithCode();
    await waitFor(() => expect(pairResponse).toHaveBeenCalledOnce());
    h.setWireResponse(async () => json({ messages: [wireItem("Mail missed during pairing")] }));
    h.reopen();
    h.wireFrame();
    await act(async () => {});
    expect(h.wireCalls()).toHaveLength(2);
    expect(screen.getByText("Confirmed inbox")).toBeInTheDocument();

    await act(async () => {
      pairing.resolve(json({ message: "Fixture pairing denied" }, 401));
      await pairing.promise;
    });
    await screen.findByText("Mail missed during pairing");
    expect(screen.getByTestId("agent-row-ferris")).toBeInTheDocument();
    expect(h.wireCalls()).toHaveLength(3);
    expect(h.wireCalls()[2][1]).toMatchObject({ cache: "no-store", credentials: "same-origin" });
    fireEvent.click(screen.getByLabelText("Close Pairing Modal"));

    h.open();
    expect(h.wireCalls()).toHaveLength(3);
    h.setWireResponse(async () => json({ messages: [wireItem("Mail on the next reconnect")] }));
    h.reopen();
    await screen.findByText("Mail on the next reconnect");
    expect(h.wireCalls()).toHaveLength(4);
  });
});

describe("App transcript observation ownership", () => {
  const response = (body: unknown, status = 200) => new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
  const observed = (content: string) => response({ session_id: "session-a", turns: content ? [turn({ index: 0, content })] : [], queue: [], is_busy: false });
  function harness(
    initialRead?: (target: string) => Promise<Response>,
    { adapter = "claude", send, sessionDiscovered = true, projects = [] }:
      { adapter?: string; send?: (request: PromptRequest) => Response; sessionDiscovered?: boolean; projects?: typeof TEST_PROJECTS } = {},
  ) {
    let sessions: DiscoveredSessionSummary[] = sessionDiscovered
      ? [{ id: "session-a", source: "route", adapter, persona: "ferris", status: "active", updated_at: "t1" }]
      : [];
    let rosterRoutes: typeof sessions = [];
    let read: (target: string) => Promise<Response> = initialRead ?? (async () => observed("Last good history"));
    let readSessions = async () => response({ sessions });
    let listener: ((frame: unknown) => void) | undefined;
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/auth/session")) return response({ authenticated: true, authority: { tier: "owner", login: "owner" } });
      if (url.includes("/transcript")) return read(url);
      if (url.endsWith("/sessions/session-a/prompt") && init?.method === "POST" && send) {
        return send(JSON.parse(String(init.body)));
      }
      if (url.endsWith("/agents")) return response({ agents: TEST_WORKSPACE_AGENTS, routes: rosterRoutes });
      if (url.endsWith("/sessions")) return readSessions();
      if (url.endsWith("/projects")) return response({ projects });
      return response({});
    });
    const api = new HubApiClient({ fetchImpl: fetchImpl as typeof fetch });
    const ws = { setToken: vi.fn(), connect: vi.fn(), disconnect: vi.fn(), onStatusChange: () => () => {}, subscribe: (topic: string, cb: (frame: unknown) => void) => { if (topic === "session") listener = cb; return () => {}; } } as unknown as HubWsClient;
    const view = render(<App apiClient={api} wsClient={ws} />);
    return { ...view, api, ws, fetchImpl, setRead: (next: typeof read) => { read = next; }, setSessionsRead: (next: typeof readSessions) => { readSessions = next; }, setSessions: (next: typeof sessions) => { sessions = next; }, setRosterRoutes: (next: typeof rosterRoutes) => { rosterRoutes = next; }, refresh: (data?: Record<string, unknown>) => act(() => listener?.({ type: "event", topic: "session", event: data ? "prompt_sent" : "updated", data: data ?? {} })) };
  }

  it("holds prompt and queue receipts to the launched session when discovery lists only its sibling", async () => {
    const launched = "codex:ferris";
    const native = "new-native-thread";
    const sibling = "older-same-persona-session";
    const item = { id: "launched-queue", session_id: launched, prompt: "Prompt held in new launch", by: "owner", created_at: "now" };
    const nativeItem = { ...item, id: "native-queue", session_id: native, prompt: "Native queue after discovery gap" };
    let nativeOmitted = false;
    const h = harness(async (url) => {
      const session = url.includes(encodeURIComponent(launched)) ? launched : url.includes(native) ? native : sibling;
      return response({
        session_id: session, turns: [], is_busy: false,
        queue: session === launched ? [item] : session === native && nativeOmitted ? [nativeItem] : [],
        context_usage: { used_tokens: 150_000, max_tokens: 200_000 },
      });
    }, { sessionDiscovered: false, projects: TEST_PROJECTS });
    const older = { id: sibling, source: "route", adapter: "codex", persona: "ferris", status: "active", updated_at: "t1",
      hosted_launch: { session_id: launched, hydration_generation: "old-launch-generation" } };
    h.setSessions([older]);
    vi.spyOn(h.api, "getVendors").mockResolvedValue(launchVendors(["codex"]));
    vi.spyOn(h.api, "getVendorCatalog").mockImplementation(async (vendor) => parseVendorCatalogResponse(goldenCatalogJson(vendor), vendor));
    vi.spyOn(h.api, "spinUpSession").mockResolvedValue({
      session_id: launched, persona: "ferris", project: "FerroLoop", role: "lead",
      vendor: "codex", node_id: "local", hosted: true, status: "running", hydration_dispatched: true,
      hydration_generation: "new-launch-generation",
    });
    const foreignReceipt: PromptResponse = {
      session_id: sibling, delivery_stage: "app_server_accepted", delivered: true,
      effective_body: "Foreign optimistic turn", is_busy: true,
      queue: [{ ...item, id: "foreign-row", prompt: "Foreign queue entry" }],
    };
    const post = vi.spyOn(h.api, "sendSessionPrompt").mockResolvedValue(foreignReceipt);
    const sendQueued = vi.spyOn(h.api, "sendQueuedPromptNow").mockResolvedValue(foreignReceipt);
    const patchQueued = vi.spyOn(h.api, "updateQueuedPrompt").mockResolvedValue({
      session_id: sibling, prompt_id: item.id, status: "updated", queued_prompt: item, queue: [],
    });

    fireEvent.click(await screen.findByTestId("spin-up-agent-btn"));
    fireEvent.change(await screen.findByTestId("spin-up-persona-input"), { target: { value: "ferris" } });
    fireEvent.change(screen.getByTestId("spin-up-project-select"), { target: { value: "ferroloop" } });
    const launch = screen.getByTestId("spin-up-submit-btn");
    await waitFor(() => expect(launch).toBeEnabled());
    fireEvent.click(launch);
    await waitFor(() => expect(screen.queryByTestId("spin-up-agent-modal")).toBeNull());
    await screen.findByText(item.prompt);

    const composer = screen.getByLabelText("Message", { exact: true });
    fireEvent.change(composer, { target: { value: "Keep this unconfirmed draft" } });
    fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    await screen.findByText(/Delivery unconfirmed/);
    expect(post).toHaveBeenCalledExactlyOnceWith(launched, expect.objectContaining({ prompt: "Keep this unconfirmed draft" }));
    expect(screen.queryByText("Keep this unconfirmed draft")).toBeNull();
    expect(screen.queryByText("Foreign optimistic turn")).toBeNull();
    expect(screen.queryByText("Foreign queue entry")).toBeNull();

    fireEvent.click(screen.getByTestId(`queued-edit-${item.id}`));
    fireEvent.change(screen.getByTestId(`queued-edit-input-${item.id}`), { target: { value: "Do not apply a sibling receipt" } });
    fireEvent.click(screen.getByTestId(`queued-save-${item.id}`));
    await waitFor(() => expect(patchQueued).toHaveBeenCalledExactlyOnceWith(launched, item.id, "Do not apply a sibling receipt"));
    await waitFor(() => expect(screen.getByTestId(`queued-edit-input-${item.id}`)).toBeVisible());
    fireEvent.click(screen.getByTestId(`queued-edit-cancel-${item.id}`));
    fireEvent.click(screen.getByTestId(`queued-send-now-${item.id}`));
    await waitFor(() => expect(sendQueued).toHaveBeenCalledExactlyOnceWith(launched, item.id));
    await waitFor(() => expect(screen.getByTestId(`queued-send-now-${item.id}`)).toBeDisabled());
    expect(screen.queryByText("Foreign optimistic turn")).toBeNull();
    expect(screen.queryByText("Foreign queue entry")).toBeNull();

    h.setSessions([older, { ...older, id: native,
      hosted_launch: { session_id: launched, hydration_generation: "new-launch-generation" } }]);
    h.refresh();
    await waitFor(() => expect(screen.getByTestId("session-selector")).toHaveValue(native));
    post.mockResolvedValueOnce({
      session_id: native, delivery_stage: "app_server_accepted", delivered: true,
      effective_body: "Confirmed by the launched native session",
    });
    fireEvent.change(screen.getByLabelText("Message", { exact: true }), { target: { value: "Send to the confirmed native session" } });
    fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    await waitFor(() => expect(post).toHaveBeenLastCalledWith(native, expect.objectContaining({ prompt: "Send to the confirmed native session" })));
    expect(await screen.findByText(/Codex app server accepted the submission/)).toBeVisible();

    nativeOmitted = true;
    h.setSessions([older]);
    h.refresh();
    await screen.findByText(nativeItem.prompt);
    expect(screen.getByTestId("session-selector")).toHaveValue(native);

    post.mockResolvedValueOnce({ session_id: native, delivery_stage: "app_server_accepted", delivered: true });
    fireEvent.change(screen.getByLabelText("Message", { exact: true }), { target: { value: "Send after discovery gap" } });
    fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    await waitFor(() => expect(post).toHaveBeenLastCalledWith(native, expect.objectContaining({ prompt: "Send after discovery gap" })));

    const editedNativeItem = { ...nativeItem, prompt: "Edit native queue" };
    patchQueued.mockResolvedValueOnce({
      session_id: native, prompt_id: nativeItem.id, status: "updated", queued_prompt: editedNativeItem, queue: [editedNativeItem],
    });
    fireEvent.click(screen.getByTestId(`queued-edit-${nativeItem.id}`));
    fireEvent.change(screen.getByTestId(`queued-edit-input-${nativeItem.id}`), { target: { value: "Edit native queue" } });
    fireEvent.click(screen.getByTestId(`queued-save-${nativeItem.id}`));
    await waitFor(() => expect(patchQueued).toHaveBeenLastCalledWith(native, nativeItem.id, "Edit native queue"));

    sendQueued.mockResolvedValueOnce({ session_id: native, delivery_stage: "app_server_accepted", delivered: true });
    fireEvent.click(screen.getByTestId(`queued-send-now-${nativeItem.id}`));
    await waitFor(() => expect(sendQueued).toHaveBeenLastCalledWith(native, nativeItem.id));

    const cancelQueued = vi.spyOn(h.api, "cancelQueuedPrompt").mockResolvedValue({
      session_id: native, prompt_id: nativeItem.id, status: "cancelled", queue: [],
    });
    fireEvent.click(screen.getByTestId(`queued-cancel-${nativeItem.id}`));
    await waitFor(() => expect(cancelQueued).toHaveBeenCalledExactlyOnceWith(native, nativeItem.id));

    post.mockResolvedValueOnce({ session_id: native, delivery_stage: "app_server_accepted", delivered: true });
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    const compact = await screen.findByTestId("compact-context-btn");
    await waitFor(() => expect(compact).toBeEnabled());
    fireEvent.click(compact);
    await waitFor(() => expect(post).toHaveBeenLastCalledWith(native, expect.objectContaining({ prompt: "/compact" })));
  });

  it("keeps ordinary Send visible through uncertain completion and a Hub-observed queue drain", async () => {
    const sessionId = "session-a";
    const startedAt = new Date().toISOString();
    const firstPrompt = "A fast Codex request";
    const queuedPrompt = "The ordinary follow-up";
    const pending = { id: "follow-up", session_id: sessionId, prompt: queuedPrompt, by: "owner", created_at: startedAt };
    const receipt = { session_id: sessionId, persona: "ferris", is_busy: true, accepted_at: startedAt,
      effective_body: firstPrompt, queued: false, delivered: true, delivery_stage: "vendor_queued",
      in_flight_unconfirmed: true, queue: [] };
    const completed = [
      turn({ index: 0, content: "Ready for an ordinary prompt" }),
      turn({ index: 1, role: "user", content: firstPrompt, created_at: startedAt }),
      turn({ index: 2, content: "The fast reply is complete", created_at: startedAt }),
    ];
    let observation: SessionTranscriptResponse = {
      session_id: sessionId, resolved_session_id: sessionId, queue_epoch: "fixture", turns: completed.slice(0, 1),
      is_busy: false, in_flight_unconfirmed: false, queue: [],
    };
    const send = vi.fn((request: PromptRequest) => {
      if (request.prompt === firstPrompt) {
        observation = { ...observation, turns: completed, is_busy: true, in_flight_unconfirmed: true };
        return response(receipt);
      }
      expect(request.prompt).toBe(queuedPrompt);
      observation = { ...observation, queue: [pending] };
      return response({ session_id: sessionId, status: "queued", queued: true, is_busy: true, queue: [pending] });
    });
    const h = harness(async () => response(observation), { adapter: "codex", send });
    const sendOrdinary = (prompt: string) => {
      fireEvent.change(screen.getByLabelText("Message", { exact: true }), { target: { value: prompt } });
      fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    };
    const firstPromptCards = () => screen.getAllByTestId(/^turn-card-/)
      .filter((card) => within(card).queryByText(firstPrompt));
    await screen.findByText("Ready for an ordinary prompt");
    sendOrdinary(firstPrompt);
    await screen.findByText("The fast reply is complete");
    await screen.findByText(/Previous send could not be confirmed/);
    expect.soft(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect.soft(screen.queryByTestId("thinking-activity-dot")).toBeNull();
    expect.soft(screen.getByTestId("activity-tag-ferris")).not.toHaveAttribute("data-activity", "working");
    expect(firstPromptCards()).toHaveLength(1);

    sendOrdinary(queuedPrompt);
    await screen.findByText("Wait reason unavailable.");
    expect(within(screen.getByTestId("prompt-queue-bar")).getByText(queuedPrompt)).toBeInTheDocument();

    observation = { ...observation, in_flight_unconfirmed: false };
    h.refresh();
    await waitFor(() => expect(screen.queryByText(/Previous send could not be confirmed/)).toBeNull());
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy · Waiting for confirmation");
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(screen.getByTestId("prompt-queue-bar")).toBeInTheDocument();

    observation = { ...observation, is_busy: false, in_flight_unconfirmed: false };
    h.refresh();
    await waitFor(() => expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle"));
    expect(screen.queryByText(/Previous send could not be confirmed/)).toBeNull();
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(screen.getByTestId("prompt-queue-bar")).toBeInTheDocument();

    const running = [...completed, turn({ index: 3, role: "user", content: queuedPrompt, created_at: startedAt })];
    observation = { ...observation, turns: running, is_busy: true, in_flight_unconfirmed: true, queue: [] };
    h.refresh();
    await screen.findByTestId("live-thinking-indicator");
    expect(screen.getByText(/Previous send could not be confirmed/)).toBeInTheDocument();
    expect(screen.queryByTestId("prompt-queue-bar")).toBeNull();

    observation = { ...observation, is_working: false };
    h.refresh();
    await waitFor(() => expect(screen.queryByTestId("live-thinking-indicator")).toBeNull());
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy · Waiting for confirmation");
    expect(screen.getByText(/Previous send could not be confirmed/)).toBeInTheDocument();
    expect(screen.getByTestId("activity-tag-ferris")).not.toHaveAttribute("data-activity", "working");

    observation = { ...observation, is_working: true, is_busy: false };
    h.refresh();
    await screen.findByTestId("live-thinking-indicator");
    expect(screen.getByTestId("activity-tag-ferris")).toHaveAttribute("data-activity", "working");
    expect(screen.getByText(/Previous send could not be confirmed/)).toBeInTheDocument();

    h.setRead(async () => response({ ...observation, code: "transcript_unavailable" }, 503));
    h.refresh();
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(screen.getByTestId("activity-tag-ferris")).not.toHaveAttribute("data-activity", "working");

    observation = { ...observation, is_working: undefined, in_flight_unconfirmed: false };
    h.setRead(async () => response(observation));
    h.refresh();
    await waitFor(() => expect(screen.queryByText(/History refresh unavailable/)).toBeNull());
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();

    observation = { ...observation, turns: [...running, turn({ index: 4, content: "The follow-up reply is complete" })] };
    h.refresh();
    await screen.findByText("The follow-up reply is complete");
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();

    // Hold the refresh after replaying an old receipt so it cannot mask a false activity flash.
    let finishRefresh!: (result: Response) => void;
    const refresh = new Promise<Response>((resolve) => { finishRefresh = resolve; });
    h.setRead(() => refresh);
    h.refresh(receipt);
    expect.soft(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect.soft(screen.getByTestId("activity-tag-ferris")).not.toHaveAttribute("data-activity", "working");
    expect(firstPromptCards()).toHaveLength(1);
    await act(async () => { finishRefresh(response(observation)); await refresh; });
    expect(screen.queryByTestId("prompt-queue-bar")).toBeNull();
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    expect(send.mock.calls.map(([request]) => [request.prompt, request.send_now])).toEqual([
      [firstPrompt, false], [queuedPrompt, false],
    ]);
  });

  it("shares overlapping passive concrete startup reads and applies the first response", async () => {
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let concreteReads = 0;
    const h = harness(async (target) => {
      if (!target.endsWith("/sessions/session-a/transcript")) return observed("Alias history");
      concreteReads += 1;
      return pending;
    });
    await waitFor(() => expect(concreteReads).toBeGreaterThan(0));
    // Flush the effect that responds to bootstrap's session list while the read is held.
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 50)); });
    expect(concreteReads).toBe(1);
    await act(async () => {
      release(response({ session_id: "session-a", turns: [turn({ index: 0, content: "Shared history" })], queue: [{ id: "shared-queue", session_id: "session-a", prompt: "Shared queue", by: "owner", created_at: "now" }], is_busy: false }));
      await pending;
    });
    await screen.findByText("Shared history");
    await screen.findByText("Shared queue");
    h.setRead(async () => observed("Fresh after settlement"));
    h.refresh();
    await screen.findByText("Fresh after settlement");
    expect(h.fetchImpl.mock.calls.filter(([input]) => String(input).endsWith("/sessions/session-a/transcript"))).toHaveLength(2);
    h.unmount();
  });

  it("keeps an explicit Git refresh fresh while a selection read is pending", async () => {
    const h = harness();
    await screen.findByText("Last good history");
    fireEvent.click(screen.getByTestId("split-view-toggle"));
    fireEvent.click(screen.getByTestId("right-panel-tab-git"));
    const refreshButton = await screen.findByTestId("git-refresh-btn");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let concreteReads = 0;
    let refreshing = false;
    h.setRead(async (target) => {
      if (!target.endsWith("/sessions/session-a/transcript")) return observed("Other history");
      concreteReads++;
      return refreshing ? response({ error: "Denied" }, 403) : pending;
    });
    let releaseDiscovery!: (result: Response) => void;
    const discovery = new Promise<Response>((resolve) => { releaseDiscovery = resolve; });
    let sessionReads = 0;
    h.setSessionsRead(async () => {
      sessionReads++;
      return sessionReads === 1 ? discovery : response({ sessions: [{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }] });
    });
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await waitFor(() => expect(sessionReads).toBe(1));
    fireEvent.click(screen.getByTestId("agent-row-ferris"));
    await waitFor(() => expect(concreteReads).toBeGreaterThan(0));
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 50)); });
    expect(concreteReads).toBe(1);
    const previousReads = concreteReads;
    refreshing = true;
    fireEvent.click(refreshButton);
    await waitFor(() => expect(concreteReads).toBe(previousReads + 1));
    await screen.findByText("History access denied");
    await act(async () => { release(observed("Old selection history")); await pending; });
    expect(screen.queryByText("Old selection history")).toBeNull();
    expect(screen.getByText("History access denied")).toBeInTheDocument();
    h.unmount();
    releaseDiscovery(response({ sessions: [] }));
  });

  it.each(["503", "network", "malformed"])("keeps same-session history and metadata on %s then accepts recovery and observed empty", async (failure) => {
    const h = harness();
    await screen.findByText("Last good history");
    h.setRead(async () => {
      if (failure === "network") throw new TypeError("offline");
      return failure === "503" ? response({ code: "transcript_unavailable" }, 503) : response({ session_id: "session-a" });
    });
    h.refresh();
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.getByText("Last good history")).toBeInTheDocument();
    h.setRead(async () => observed("Recovered history")); h.refresh();
    await screen.findByText("Recovered history");
    expect(screen.queryByText("History refresh unavailable; showing last loaded history")).toBeNull();
    h.setRead(async () => observed("")); h.refresh();
    await waitFor(() => expect(screen.queryByText("Recovered history")).toBeNull());
    h.unmount();
  });

  it.each([["implicit", "503"], ["implicit", "network"], ["explicit", "503"], ["explicit-non-first", "503"]])("retains %s same-session history and metadata through actual triage navigation and %s", async (preference, failure) => {
    const richHistory = () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Same-target triage history" })], is_busy: true,
      queue: [{ id: "same-target-held", session_id: "session-a", prompt: "Same-target held prompt", by: "owner", created_at: "now", delivery_state: "unconfirmed" }],
      context_usage: { used_tokens: 50000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "Same-target quota" } });
    const h = harness(async (target) => target.includes("session-b")
      ? response({ session_id: "session-b", turns: [turn({ index: 0, content: "Alternate concrete baseline" })], queue: [], is_busy: false })
      : richHistory());
    const sameTarget = { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "failed", updated_at: "t1" };
    const alternate = { id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" };
    h.setSessions(preference === "explicit-non-first" ? [alternate, sameTarget] : [sameTarget, alternate]);
    if (preference === "explicit-non-first") {
      await screen.findByText("Alternate concrete baseline");
      fireEvent.change(screen.getByTestId("session-selector"), { target: { value: "session-a" } });
      await screen.findByText("Same-target triage history");
    } else {
      await screen.findByText("Same-target triage history");
    }
    if (preference === "explicit") {
      // Establish an explicit preference using genuine different-value changes.
      fireEvent.change(screen.getByTestId("session-selector"), { target: { value: "session-b" } });
      await screen.findByText("Alternate concrete baseline");
      fireEvent.change(screen.getByTestId("session-selector"), { target: { value: "session-a" } });
      await screen.findByText("Same-target triage history");
    }
    await screen.findByText("Same-target held prompt");
    const assertBaseline = () => {
      expect(screen.getByText("Same-target triage history")).toBeInTheDocument();
      expect(screen.getByText("Same-target held prompt")).toBeInTheDocument();
      expect(screen.getByTestId("queued-send-now-same-target-held")).toBeDisabled();
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
      expect(screen.getByTestId("quota-exhausted-toolbar-pill")).toBeInTheDocument();
      fireEvent.click(screen.getByTestId("quota-exhausted-toolbar-pill"));
      expect(screen.getByTestId("context-level-text")).toHaveTextContent("50k");
      expect(screen.getByTestId("context-max")).toHaveTextContent("200k");
      fireEvent.click(screen.getByTestId("close-agent-settings-btn"));
    };
    assertBaseline();
    const send = vi.spyOn(h.api, "sendSessionPrompt");
    const sendQueued = vi.spyOn(h.api, "sendQueuedPromptNow");
    const reset = vi.spyOn(h.api, "clearSession");
    fireEvent.click(screen.getByTestId("left-panel-tab-triage"));
    const incident = await screen.findByTestId("triage-incident-attempt-session-session-a");
    let release!: (result: Response) => void;
    let reject!: (error: Error) => void;
    const pending = new Promise<Response>((resolve, rejectRead) => { release = resolve; reject = rejectRead; });
    let started = false;
    h.setRead(async () => { started = true; return pending; });
    // The real card invokes onSelectAgent followed by onSelectSession for the
    // displayed session, including when its session preference was implicit.
    fireEvent.click(incident);
    await waitFor(() => expect(started).toBe(true));
    assertBaseline();
    await act(async () => {
      if (failure === "network") reject(new TypeError("offline"));
      else release(response({ code: "transcript_unavailable" }, 503));
      await pending.catch(() => {});
    });
    await screen.findByText("History refresh unavailable; showing last loaded history");
    assertBaseline();
    h.setRead(async () => observed("Stable same-target recovery")); h.refresh();
    await screen.findByText("Stable same-target recovery");
    expect(screen.queryByText("History refresh unavailable; showing last loaded history")).toBeNull();
    h.setRead(async () => observed("")); h.refresh();
    await waitFor(() => expect(screen.queryByText("Stable same-target recovery")).toBeNull());
    expect(screen.queryByText("Same-target triage history")).toBeNull();
    expect(screen.queryByText("Same-target held prompt")).toBeNull();
    expect(send).not.toHaveBeenCalled();
    expect(sendQueued).not.toHaveBeenCalled();
    expect(reset).not.toHaveBeenCalled();
    h.unmount();
  });

  it("masks a different-session triage target and rejects the old selected response", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Before different-target navigation" })], is_busy: true,
      queue: [{ id: "previous-target", session_id: "session-a", prompt: "Previous target queue", by: "owner", created_at: "now" }],
      context_usage: { used_tokens: 50000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "Previous target quota" } }));
    h.setSessions([{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      { id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "failed", updated_at: "t1" }]);
    await screen.findByText("Before different-target navigation");
    await screen.findByText("Previous target queue");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    fireEvent.click(screen.getByTestId("left-panel-tab-triage"));
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    fireEvent.click(await screen.findByTestId("triage-incident-attempt-session-session-b"));
    expect(screen.queryByText("Before different-target navigation")).toBeNull();
    expect(screen.queryByText("Previous target queue")).toBeNull();
    expect(screen.queryByTestId("quota-exhausted-toolbar-pill")).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    await act(async () => { release(observed("Late previous-session response")); await pending; });
    await screen.findByText("History unavailable");
    expect((screen.getByTestId("session-selector") as HTMLSelectElement).value).toBe("session-b");
    expect(screen.queryByText("Late previous-session response")).toBeNull();
    expect(screen.queryByText("Before different-target navigation")).toBeNull();
    expect(screen.queryByText("Previous target queue")).toBeNull();
    h.unmount();
  });

  it("does not install persona badge history into a different concrete session", async () => {
    const h = harness(); await screen.findByText("Last good history");
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }, { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }]);
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503)); h.refresh();
    await waitFor(() => expect((screen.getByTestId("session-selector") as HTMLSelectElement).value).toBe("session-b"));
    expect(screen.queryByText("Last good history")).toBeNull();
    await screen.findByText("History unavailable");
    h.unmount();
  });

  it.each([401, 403])("clears history on denied transcript %s", async (status) => {
    const h = harness(); await screen.findByText("Last good history");
    h.setRead(async () => response({ error: "Denied" }, status)); h.refresh();
    await waitFor(() => expect(screen.queryByText("Last good history")).toBeNull());
    expect(screen.queryByText("History refresh unavailable; showing last loaded history")).toBeNull();
    h.unmount();
  });
  it.each(["success", "failure", "401", "403"])("rejects old initial success and its queue/context after newer %s", async (latest) => {
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    const readInitial = vi.fn(async (target: string) => target.includes("session-a") ? pending : observed("Alias history"));
    const h = harness(readInitial);
    await waitFor(() => expect(readInitial).toHaveBeenCalledWith(expect.stringContaining("session-a")));
    const readNewer = vi.fn(async (target: string) => {
      if (!target.includes("session-a")) return observed("Alias history");
      return latest === "success" ? observed("Newest history") : latest === "failure" ? response({ code: "transcript_unavailable" }, 503) : response({ error: "Denied" }, Number(latest));
    });
    h.setRead(readNewer);
    h.refresh();
    await waitFor(() => expect(readNewer).toHaveBeenCalledWith(expect.stringContaining("session-a")));
    if (latest === "success") await screen.findByText("Newest history");
    else if (latest === "failure") await screen.findByText("History unavailable");
    else await screen.findByText("History access denied");
    await act(async () => { release(response({ session_id: "session-a", turns: [turn({ index: 7, content: "Old response" })], is_busy: true, queue: [{ id: "old", prompt: "Old queued prompt" }], context_usage: { used_tokens: 199999, max_tokens: 200000 } })); await pending; });
    expect(screen.queryByText("Old response")).toBeNull();
    expect(screen.queryByText("Old queued prompt")).toBeNull();
    if (latest === "success") expect(screen.getByText("Newest history")).toBeInTheDocument();
    if (latest === "failure") expect(screen.getByText("History unavailable")).toBeInTheDocument();
    h.unmount();
  });

  it("rejects A to B to A old reads", async () => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    h.setRead(async () => pending); h.refresh();
    await waitFor(() => expect(h.fetchImpl.mock.calls.filter(([input]) => String(input).includes("/transcript")).length).toBeGreaterThan(3));
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    expect(screen.queryByText("Last good history")).toBeNull();
    h.setRead(async () => observed("Current A"));
    fireEvent.click(screen.getByTestId("agent-row-ferris"));
    await screen.findByText("Current A");
    await act(async () => { release(observed("Old A")); await pending; });
    expect(screen.queryByText("Old A")).toBeNull();
    expect(screen.getByText("Current A")).toBeInTheDocument();
    h.unmount();
  });

  it.each(["clear", "reforge"] as const)("delegates %s once and rejects a pre-reset pending transcript", async (mode) => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    const clear = vi.spyOn(h.api, "clearSession").mockImplementation(async () => {
      h.setRead(async () => observed("")); return { ok: true } as never;
    });
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
    fireEvent.click(screen.getByTestId(`clear-modal-${mode}-btn`));
    await waitFor(() => expect(clear).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(screen.queryByText("Last good history")).toBeNull());
    await act(async () => { release(observed("Pre-reset history")); await pending; });
    expect(screen.queryByText("Pre-reset history")).toBeNull();
    expect(clear).toHaveBeenCalledWith("session-a", mode);
    h.unmount();
  });

  it.each(["clear", "reforge", "teardown"] as const)("failed %s retains last good history and permits a later refresh", async (mode) => {
    const h = harness(); await screen.findByText("Last good history");
    if (mode === "teardown") vi.spyOn(h.api, "decommissionSession").mockRejectedValue(new Error("Reset refused"));
    else vi.spyOn(h.api, "clearSession").mockRejectedValue(new Error("Reset refused"));
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    if (mode === "teardown") {
      fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
      fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
      fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    } else {
      fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
      fireEvent.click(screen.getByTestId(`clear-modal-${mode}-btn`));
    }
    await screen.findByText("Reset refused");
    expect(screen.getByText("Last good history")).toBeInTheDocument();
    h.setRead(async () => observed("After failed reset")); h.refresh();
    await screen.findByText("After failed reset");
    h.unmount();
  });

  it("successful teardown rejects its pending transcript and cache", async () => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    vi.spyOn(h.api, "decommissionSession").mockResolvedValue({ ok: true } as never);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
    fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
    fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    await waitFor(() => expect(screen.queryByText("Last good history")).toBeNull());
    await act(async () => { release(observed("Old teardown history")); await pending; });
    expect(screen.queryByText("Old teardown history")).toBeNull();
    h.unmount();
  });

  it("does not retain an unresolved alias's previous successful observation", async () => {
    const h = harness(); await screen.findByText("Last good history");
    h.setSessions([]);
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await screen.findByText("History unavailable");
    expect(screen.queryByText("Last good history")).toBeNull();
    expect(screen.queryByTestId("chat-empty-state")).toBeNull();
    h.unmount();
  });

  it("rejects old principal reads after logout and relogin at the same authority tier", async () => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    vi.spyOn(h.api, "logout").mockResolvedValue({} as never);
    vi.spyOn(h.api, "pair").mockResolvedValue({ authenticated: true, authority: { tier: "owner", login: "other-owner" } });
    fireEvent.click(screen.getByRole("button", { name: /Sign Out/i }));
    await screen.findByPlaceholderText("Paste bearer token");
    expect(screen.queryByText("Last good history")).toBeNull();
    h.setRead(async () => observed("New principal history"));
    fireEvent.change(screen.getByPlaceholderText("Paste bearer token"), { target: { value: "other-token" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Token" }));
    await screen.findByText("New principal history");
    await act(async () => { release(response({ session_id: "session-a", turns: [turn({ index: 1, content: "Old principal secret" })], queue: [{ id: "secret", prompt: "Old principal queue" }], is_busy: true })); await pending; });
    expect(screen.queryByText("Old principal secret")).toBeNull();
    expect(screen.queryByText("Old principal queue")).toBeNull();
    expect(screen.getByText("New principal history")).toBeInTheDocument();
    h.unmount();
  });

  it.each(["sign-out in progress", "re-pair with chat unmounted"] as const)(
    "ignores a direct hold from the old App auth lifetime after %s", async (transition) => {
      const chatUnmounted = transition === "re-pair with chat unmounted";
      if (chatUnmounted) vi.stubGlobal("innerWidth", 390);
      const h = harness();
      try {
        await screen.findByText("Last good history");
        let releaseHold!: (result: PromptResponse) => void;
        const hold = new Promise<PromptResponse>((resolve) => { releaseHold = resolve; });
        vi.spyOn(h.api, "sendSessionPrompt").mockReturnValue(hold);
        let finishLogout!: (result: { authenticated: boolean }) => void;
        const logout = new Promise<{ authenticated: boolean }>((resolve) => { finishLogout = resolve; });
        vi.spyOn(h.api, "logout").mockReturnValue(logout);
        vi.spyOn(h.api, "pair").mockResolvedValue({ authenticated: true, authority: { tier: "owner", login: "next-owner" } });

        fireEvent.change(screen.getByLabelText("Message"), { target: { value: "Draft from the old App login" } });
        fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
        expect(screen.getByTestId("optimistic-user-turn")).toBeInTheDocument();
        if (chatUnmounted) {
          fireEvent.click(screen.getByTestId("phone-tab-agents"));
          expect(screen.queryByLabelText("Message")).toBeNull();
          fireEvent.click(screen.getByTestId("phone-tab-more"));
          fireEvent.click(screen.getByTestId("phone-more-action-logout"));
          await act(async () => { finishLogout({ authenticated: false }); await logout; });
          fireEvent.change(await screen.findByPlaceholderText("Paste bearer token"), { target: { value: "next-token" } });
          fireEvent.click(screen.getByRole("button", { name: "Save Token" }));
          await waitFor(() => expect(screen.queryByPlaceholderText("Paste bearer token")).toBeNull());
        } else {
          fireEvent.click(screen.getByRole("button", { name: /Sign Out/i }));
        }

        await act(async () => {
          releaseHold({ session_id: "session-a", status: "sent", delivered: false, queued: false, delivery_stage: "held" });
          await hold;
        });

        if (chatUnmounted) {
          expect(screen.queryByLabelText("Message")).toBeNull();
          fireEvent.click(screen.getByTestId("phone-tab-chat"));
          await screen.findByText("Last good history");
        }
        expect(screen.getByLabelText("Message")).toHaveValue("");
        expect(screen.queryByText(/Nothing was sent or queued/)).toBeNull();
        expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
        expect(window.localStorage.getItem(DRAFT_STORAGE_PREFIX + "session-a")).toBeNull();
        if (!chatUnmounted) await act(async () => { finishLogout({ authenticated: false }); await logout; });
      } finally {
        h.unmount();
        if (chatUnmounted) vi.unstubAllGlobals();
      }
    },
  );

  it("blocks direct composer sends while App sign-out is pending", async () => {
    const h = harness();
    await screen.findByText("Last good history");
    let finishLogout!: (result: { authenticated: boolean }) => void;
    const logout = new Promise<{ authenticated: boolean }>((resolve) => { finishLogout = resolve; });
    const signOut = vi.spyOn(h.api, "logout").mockReturnValue(logout);
    const send = vi.spyOn(h.api, "sendSessionPrompt").mockResolvedValue({
      session_id: "session-a", status: "sent", delivered: false, queued: false, delivery_stage: "held",
    });
    const composer = screen.getByLabelText("Message");

    try {
      fireEvent.change(composer, { target: { value: "Draft at sign-out" } });
      fireEvent.click(screen.getByRole("button", { name: /Sign Out/i }));
      expect(signOut).toHaveBeenCalledOnce();
      expect(screen.queryByPlaceholderText("Paste bearer token")).toBeNull();
      fireEvent.click(screen.getByRole("button", { name: "Send Message" }));

      expect(send).not.toHaveBeenCalled();
      expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
      expect(composer).toHaveValue("Draft at sign-out");
      fireEvent.change(composer, { target: { value: "" } });
    } finally {
      await act(async () => { finishLogout({ authenticated: false }); await logout; });
      h.unmount();
    }
  });

  it("ignores direct-held metadata after an App token change before a render", async () => {
    const h = harness();
    await screen.findByText("Last good history");
    let release!: (result: PromptResponse) => void;
    const pending = new Promise<PromptResponse>((resolve) => { release = resolve; });
    vi.spyOn(h.api, "sendSessionPrompt").mockReturnValue(pending);
    fireEvent.change(screen.getByLabelText("Message"), { target: { value: "A prompt dispatched with the old token" } });
    fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    expect(screen.getByTestId("optimistic-user-turn")).toBeInTheDocument();
    const sessionReads = h.fetchImpl.mock.calls.filter(([input]) => String(input).endsWith("/sessions")).length;

    const previousToken = h.api.getToken();
    try {
      h.api.setToken("new-token");
      await act(async () => {
        release({ session_id: "session-a", status: "sent", delivered: false, queued: false, delivery_stage: "held", is_busy: true });
        await pending;
      });

      // A current held reply would adopt its metadata and start a session refresh.
      expect(h.fetchImpl.mock.calls.filter(([input]) => String(input).endsWith("/sessions"))).toHaveLength(sessionReads);
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
      expect(screen.getByLabelText("Message")).toHaveValue("");
      expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
    } finally {
      h.unmount();
      h.api.setToken(previousToken);
    }
  });

  it("rejects old auth initial bulk work after reauthentication", async () => {
    const h = harness();
    let release!: (result: never) => void;
    const pending = new Promise<never>((resolve) => { release = resolve; });
    vi.spyOn(h.api, "getSettings").mockImplementationOnce(() => pending);
    await screen.findByText("Last good history");
    vi.spyOn(h.api, "logout").mockResolvedValue({} as never);
    vi.spyOn(h.api, "pair").mockResolvedValue({ authenticated: true, authority: { tier: "owner", login: "other-owner" } });
    fireEvent.click(screen.getByRole("button", { name: /Sign Out/i }));
    await screen.findByPlaceholderText("Paste bearer token");
    h.setSessions([{ id: "new-session", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "new" }]);
    h.setRead(async () => observed("New initial history"));
    fireEvent.change(screen.getByPlaceholderText("Paste bearer token"), { target: { value: "other-token" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Token" }));
    await screen.findByText("New initial history");
    const readsBefore = h.fetchImpl.mock.calls.filter(([input]) => String(input).includes("/transcript")).length;
    await act(async () => { release({} as never); await pending; });
    const laterTargets = h.fetchImpl.mock.calls.filter(([input]) => String(input).includes("/transcript")).slice(readsBefore);
    expect(laterTargets.every(([input]) => String(input).includes("/new-session/transcript"))).toBe(true);
    expect(screen.getByText("New initial history")).toBeInTheDocument();
    h.unmount();
  });

  it("does not start a queued refresh after unmount", async () => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    h.refresh(); h.unmount();
    const before = h.fetchImpl.mock.calls.length;
    await act(async () => { release(observed("Unmounted history")); await pending; });
    expect(h.fetchImpl).toHaveBeenCalledTimes(before);
  });

  it("retains confirmed optimistic output during initial unavailable reads without calling it observed history", async () => {
    const h = harness(async () => response({ code: "transcript_unavailable" }, 503));
    await screen.findByText("History unavailable");
    await waitFor(() => expect(h.fetchImpl.mock.calls.some(([input]) => String(input).includes("/session-a/transcript"))).toBe(true));
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "Confirmed outbound message", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-0")).getByText("Confirmed outbound message")).toBeInTheDocument());
    await screen.findByText("History unavailable");
    expect(within(screen.getByTestId("turn-card-0")).getByText("Confirmed outbound message")).toBeInTheDocument();
    expect(screen.queryByText("History refresh unavailable; showing last loaded history")).toBeNull();
    h.unmount();
  });

  it("refreshes background Codex activity at a fixed registration stamp, including age expiry", async () => {
    const initialTime = Date.now();
    const now = vi.spyOn(Date, "now").mockReturnValue(initialTime);
    const existingTurns = [turn({ index: 1, role: "user", content: "Check the fixed registration." })];
    let working = false;
    let codexReads = 0;
    let claudeReads = 0;
    let latestActivityRead: Promise<Response> | undefined;
    const h = harness(async (target) => {
      if (target.includes("jarvis-fixed")) {
        codexReads++;
        return latestActivityRead ?? response({
          session_id: "jarvis-fixed",
          turns: existingTurns,
          is_working: working,
        });
      }
      if (target.includes("fiona-fixed")) {
        claudeReads++;
        return response({ session_id: "fiona-fixed", turns: [] });
      }
      return observed("Last good history");
    });
    const selected = { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "registration" };
    h.setSessions([
      selected,
      { ...selected, id: "jarvis-fixed", persona: "jarvis", adapter: "codex" },
      { ...selected, id: "fiona-fixed", persona: "fiona" },
    ]);
    try {
      await screen.findByText("Last good history");
      await waitFor(() => expect(claudeReads).toBeGreaterThan(0));
      const initialCodexReads = codexReads;
      const initialClaudeReads = claudeReads;
      const jarvisActivity = () => screen.getByTestId("activity-tag-jarvis");
      expect(jarvisActivity()).not.toHaveAttribute("data-activity", "working");

      working = true;
      now.mockReturnValue(initialTime + ROSTER_POLL_INTERVAL_MS - 1);
      await act(async () => { h.refresh(); });
      expect(codexReads).toBe(initialCodexReads);

      now.mockReturnValue(initialTime + ROSTER_POLL_INTERVAL_MS);
      h.refresh();
      await waitFor(() => expect(jarvisActivity()).toHaveAttribute("data-activity", "working"));
      expect(codexReads).toBe(initialCodexReads + 1);

      // Hub's native activity expires with time. Neither the fixed route nor its turns get another write.
      now.mockReturnValue(initialTime + ROSTER_POLL_INTERVAL_MS + 5 * 60_000 + 1);
      let release!: (result: Response) => void;
      latestActivityRead = new Promise<Response>((resolve) => { release = resolve; });
      h.refresh();
      await waitFor(() => expect(codexReads).toBe(initialCodexReads + 2));
      now.mockReturnValue(Date.now() + ROSTER_POLL_INTERVAL_MS);
      await act(async () => { h.refresh(); });
      expect(codexReads).toBe(initialCodexReads + 2);
      expect(jarvisActivity()).toHaveAttribute("data-activity", "working");

      await act(async () => {
        release(response({ session_id: "jarvis-fixed", turns: existingTurns, is_working: false }));
        await latestActivityRead;
      });
      expect(jarvisActivity()).not.toHaveAttribute("data-activity", "working");
      expect(claudeReads).toBe(initialClaudeReads);
    } finally {
      h.unmount();
      now.mockRestore();
    }
  });

  it("rechecks the proven background Codex route from the roster timer outside chat", async () => {
    vi.useFakeTimers({ toFake: ["Date", "setInterval", "clearInterval"] });
    const selected = { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "registration" };
    const proven = { ...selected, id: "jarvis-proven", persona: "jarvis", adapter: "codex" };
    const alternate = { ...proven, id: "jarvis-alternate" };
    let working = false;
    const h = harness(async (target) => target.includes("jarvis-proven")
      ? response({ session_id: proven.id, turns: [], is_working: working })
      : observed("Last good history"));
    const getCount = (suffix: string) => h.fetchImpl.mock.calls.filter(([url]) => String(url).endsWith(suffix)).length;
    const provenRead = "/sessions/jarvis-proven/transcript";
    try {
      h.setSessions([selected, proven]);
      await screen.findByText("Last good history");
      await waitFor(() => expect(getCount(provenRead)).toBe(1));
      h.setRosterRoutes([selected, alternate, proven]);
      await act(async () => { fireEvent.click(screen.getByTestId("left-panel-tab-triage")); });
      const sessionsBeforeTick = getCount("/sessions");
      working = true;

      await act(async () => { await vi.advanceTimersByTimeAsync(ROSTER_POLL_INTERVAL_MS); });
      expect(getCount("/sessions")).toBe(sessionsBeforeTick);
      expect(getCount(provenRead)).toBe(2);
      expect(getCount("/sessions/jarvis-alternate/transcript")).toBe(0);

      let release!: (result: Response) => void;
      const historyRead = new Promise<Response>((resolve) => { release = resolve; });
      h.setSessions([selected, { ...proven, updated_at: "next-registration" }]);
      h.setRead(async (target) => target.includes("jarvis-proven") ? historyRead : observed("Last good history"));
      h.refresh();
      await waitFor(() => expect(getCount(provenRead)).toBe(3));
      // An /agents response can lag /sessions while the changed-stamp read is pending.
      await act(async () => { await vi.advanceTimersByTimeAsync(ROSTER_POLL_INTERVAL_MS); });
      expect(getCount(provenRead)).toBe(3);
      await act(async () => {
        release(response({ session_id: proven.id, turns: [], is_working: true }));
        await historyRead;
      });

      fireEvent.click(screen.getByTestId("left-panel-tab-roster"));
      expect(screen.getByTestId("activity-tag-jarvis")).toHaveAttribute("data-activity", "working");
    } finally {
      h.unmount();
      vi.useRealTimers();
    }
  });

  it("rejects a background predecessor after the same persona's concrete session changes", async () => {
    window.localStorage.setItem(LAST_SEEN_ASSISTANT_TURN_STORAGE_KEY, JSON.stringify({ jarvis: 0 }));
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let oldStarted = false;
    const h = harness(async (target) => {
      if (target.includes("jarvis-old")) { oldStarted = true; return pending; }
      if (target.includes("jarvis-new")) return response({ session_id: "jarvis-new", turns: [turn({ index: 1, content: "Current background" })] });
      return observed("Last good history");
    });
    const main = { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" };
    h.setSessions([main, { ...main, id: "jarvis-old", persona: "jarvis" }]);
    await screen.findByText("Last good history");
    await waitFor(() => expect(oldStarted).toBe(true));
    h.setSessions([main, { ...main, id: "jarvis-new", persona: "jarvis" }]); h.refresh();
    await waitFor(() => expect(screen.getByTestId("unread-badge-jarvis")).toHaveTextContent("1"));
    await act(async () => { release(response({ session_id: "jarvis-old", turns: [turn({ index: 7, content: "Old background one" }), turn({ index: 8, content: "Old background two" })], is_busy: true, context_usage: { used_tokens: 199999, max_tokens: 200000 } })); await pending; });
    expect(screen.getByTestId("unread-badge-jarvis")).toHaveTextContent("1");
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await screen.findByText("History unavailable");
    expect(screen.queryByText("Current background")).toBeNull();
    expect(screen.queryByText("Old background one")).toBeNull();
    expect(screen.queryByText("Last good history")).toBeNull();
    h.unmount();
  });

  it("preserves independently observed busy and queue metadata during a transient read failure", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Busy history" })], is_busy: true,
      queue: [{ id: "held", session_id: "session-a", prompt: "Held queue metadata", by: "owner", created_at: "now" }],
      context_usage: { used_tokens: 100000, max_tokens: 200000, source: "reported" } }));
    await screen.findByText("Busy history");
    await screen.findByText("Held queue metadata");
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503)); h.refresh();
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.getByText("Held queue metadata")).toBeInTheDocument();
    expect(screen.getByText("Busy history")).toBeInTheDocument();
    expect(screen.getByTestId("prompt-queue-bar")).toBeInTheDocument();
    h.unmount();
  });

  it("does not unmask a previous session's queue after the successor's initial failure", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Session A metadata owner" })], is_busy: true,
      queue: [{ id: "previous-queue", session_id: "session-a", prompt: "Previous session queue", by: "owner", created_at: "now" }],
      context_usage: { used_tokens: 190000, max_tokens: 200000 } }));
    await screen.findByText("Session A metadata owner");
    await screen.findByText("Previous session queue");
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }, { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }]);
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503)); h.refresh();
    await screen.findByText("History unavailable");
    expect(screen.queryByText("Previous session queue")).toBeNull();
    expect(screen.queryByTestId("live-thinking-indicator")).toBeNull();
    h.unmount();
  });

  it("defaults predecessor metadata when a discovered successor omits queue and busy", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Rich A history" })], is_busy: true,
      queue: [{ id: "old-rich", session_id: "session-a", prompt: "Rich A queue", by: "owner", created_at: "now" }],
      context_usage: { used_tokens: 190000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "Rich A quota" } }));
    await screen.findByText("Rich A queue");
    expect(screen.getByTestId("quota-exhausted-toolbar-pill")).toBeInTheDocument();
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }]);
    h.setRead(async () => response({ session_id: "session-b", resolved_session_id: "session-b", turns: [turn({ index: 0, content: "Partial B history" })] })); h.refresh();
    await screen.findByText("Partial B history");
    expect(screen.getByTestId("context-ring-ferris")).not.toHaveAttribute("data-percent", "95");
    expect(screen.queryByText("Rich A queue")).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    expect(screen.queryByTestId("quota-exhausted-toolbar-pill")).toBeNull();
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    expect(screen.getByTestId("context-level-text")).not.toHaveTextContent("190k");
    expect(screen.queryByTestId("context-max")).toBeNull();
    h.unmount();
  });

  it("preserves same-owner independently observed queue and busy across a partial transcript", async () => {
    const h = harness(); await screen.findByText("Last good history");
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    h.refresh({ session_id: "session-a", persona: "ferris", delivered: false, is_busy: true,
      queue: [{ id: "independent", session_id: "session-a", prompt: "Independent current queue", by: "owner", created_at: "now" }] });
    await screen.findByText("Independent current queue");
    await screen.findByText("History refresh unavailable; showing last loaded history");
    h.setRead(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Partial current history" })] })); h.refresh();
    await screen.findByText("Partial current history");
    expect(screen.getByText("Independent current queue")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    h.unmount();
  });

  it.each(["clear", "reforge", "teardown"] as const)("successful %s invalidates its unselected target while preserving another agent", async (mode) => {
    const h = harness();
    h.setSessions([
      { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      { id: "session-b", source: "route", adapter: "claude", persona: "jarvis", status: "active", updated_at: "t2" },
    ]);
    await screen.findByText("Last good history");
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "A pre-reset optimism", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-1")).getByText("A pre-reset optimism")).toBeInTheDocument());
    let releaseRead!: (value: Response) => void;
    const late = new Promise<Response>((resolve) => { releaseRead = resolve; });
    let oldReadStarted = false;
    h.setRead(async () => { oldReadStarted = true; return late; }); h.refresh();
    await waitFor(() => expect(oldReadStarted).toBe(true));
    let finish!: (value: never) => void;
    const mutation = new Promise<never>((resolve) => { finish = resolve; });
    const reset = vi.spyOn(h.api, mode === "teardown" ? "decommissionSession" : "clearSession").mockReturnValue(mutation);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    if (mode === "teardown") {
      fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
      fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
      fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    } else {
      fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
      fireEvent.click(screen.getByTestId(`clear-modal-${mode}-btn`));
    }
    await waitFor(() => expect(reset).toHaveBeenCalledOnce());
    h.setRead(async (target) => target.includes("session-a") ? late : response({ session_id: "session-b", turns: [turn({ index: 0, content: "B fresh history" })],
      queue: [{ id: "b-fresh", session_id: "session-b", prompt: "B fresh queue", by: "owner", created_at: "now" }], is_busy: true,
      context_usage: { used_tokens: 50000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "B fresh quota" } }));
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await screen.findByText("B fresh history"); h.refresh();
    await screen.findByText("B fresh queue");
    h.refresh({ session_id: "session-b", persona: "jarvis", effective_body: "B fresh optimism", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-1")).getByText("B fresh optimism")).toBeInTheDocument());
    await act(async () => { finish({ ok: true } as never); await mutation; });
    await act(async () => { releaseRead(observed("Late A before-reset data")); await late; });
    expect(screen.getByText("B fresh history")).toBeInTheDocument();
    expect(screen.getByText("B fresh queue")).toBeInTheDocument();
    expect(within(screen.getByTestId("turn-card-1")).getByText("B fresh optimism")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    expect(screen.getByTestId("quota-exhausted-toolbar-pill")).toHaveTextContent("B fresh quota");
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    fireEvent.click(screen.getByTestId("agent-row-ferris"));
    await act(async () => {});
    expect(screen.queryAllByText("A pre-reset optimism")).toHaveLength(0);
    expect(screen.queryByText("Last good history")).toBeNull();
    expect(screen.queryByText("Late A before-reset data")).toBeNull();
    h.unmount();
  });

  it.each(["clear", "reforge", "teardown"] as const)("successful %s preserves a discovered new session for the same persona", async (mode) => {
    const h = harness(); await screen.findByText("Last good history");
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "Old concrete optimism", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-1")).getByText("Old concrete optimism")).toBeInTheDocument());
    let finish!: (value: never) => void;
    const pending = new Promise<never>((resolve) => { finish = resolve; });
    const reset = vi.spyOn(h.api, mode === "teardown" ? "decommissionSession" : "clearSession").mockReturnValue(pending);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    if (mode === "teardown") {
      fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
      fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
      fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    } else {
      fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
      fireEvent.click(screen.getByTestId(`clear-modal-${mode}-btn`));
    }
    await waitFor(() => expect(reset).toHaveBeenCalledOnce());
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }]);
    h.setRead(async () => response({ session_id: "session-b", turns: [turn({ index: 0, content: "Discovered fresh B" })],
      queue: [{ id: "new-concrete", session_id: "session-b", prompt: "New concrete queue", by: "owner", created_at: "now" }], is_busy: true })); h.refresh();
    await screen.findByText("Discovered fresh B");
    h.refresh({ session_id: "session-b", persona: "ferris", effective_body: "New concrete optimism", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-1")).getByText("New concrete optimism")).toBeInTheDocument());
    await act(async () => { finish({ ok: true } as never); await pending; });
    expect(screen.getByText("Discovered fresh B")).toBeInTheDocument();
    expect(screen.getByText("New concrete queue")).toBeInTheDocument();
    expect(within(screen.getByTestId("turn-card-1")).getByText("New concrete optimism")).toBeInTheDocument();
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    h.setSessions([{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t3" }]); h.refresh();
    await waitFor(() => expect(screen.queryByText("Discovered fresh B")).toBeNull());
    expect(screen.queryAllByText("Old concrete optimism")).toHaveLength(0);
    h.unmount();
  });

  it("completing an unselected teardown does not supersede the successor's pending read", async () => {
    const h = harness();
    h.setSessions([
      { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" },
      { id: "session-b", source: "route", adapter: "claude", persona: "jarvis", status: "active", updated_at: "t1" },
    ]);
    await screen.findByText("Last good history");
    let finish!: (value: never) => void;
    const mutation = new Promise<never>((resolve) => { finish = resolve; });
    const reset = vi.spyOn(h.api, "decommissionSession").mockReturnValue(mutation);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
    fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
    fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    await waitFor(() => expect(reset).toHaveBeenCalledOnce());
    let release!: (value: Response) => void;
    const read = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return read; });
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await waitFor(() => expect(started).toBe(true));
    await act(async () => { finish({ ok: true } as never); await mutation; });
    await act(async () => { release(response({ session_id: "session-b", turns: [turn({ index: 0, content: "Successor pending observation" })] })); await read; });
    await screen.findByText("Successor pending observation");
    h.unmount();
  });

  it.each(["clear", "reforge", "teardown"] as const)("pending %s suppresses target reads after navigating back and failure releases them", async (mode) => {
    const h = harness(); await screen.findByText("Last good history");
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "Failure keeps A optimism", delivered: true });
    await waitFor(() => expect(within(screen.getByTestId("turn-card-1")).getByText("Failure keeps A optimism")).toBeInTheDocument());
    let fail!: (error: Error) => void;
    const pending = new Promise<never>((_resolve, reject) => { fail = reject; });
    const reset = vi.spyOn(h.api, mode === "teardown" ? "decommissionSession" : "clearSession").mockReturnValue(pending);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    if (mode === "teardown") {
      fireEvent.click(screen.getByTestId("open-decommission-modal-btn"));
      fireEvent.click(screen.getByTestId("decommission-teardown-btn"));
      fireEvent.click(screen.getByTestId("decommission-confirm-submit-btn"));
    } else {
      fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
      fireEvent.click(screen.getByTestId(`clear-modal-${mode}-btn`));
    }
    await waitFor(() => expect(reset).toHaveBeenCalledOnce());
    h.setRead(async (target) => target.includes("session-a") ? observed("Premature target observation") : observed("Other agent fresh"));
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await screen.findByText("Other agent fresh");
    fireEvent.click(screen.getByTestId("agent-row-ferris"));
    await act(async () => {});
    expect(screen.queryByText("Premature target observation")).toBeNull();
    // Reject while another view is selected: it must remain usable and A's optimism must survive.
    fireEvent.click(screen.getByTestId("agent-row-jarvis"));
    await screen.findByText("Other agent fresh");
    await act(async () => { fail(new Error("Navigated reset refused")); await pending.catch(() => {}); });
    expect(screen.getByText("Other agent fresh")).toBeInTheDocument();
    h.setRead(async () => observed("After navigated failure"));
    fireEvent.click(screen.getByTestId("agent-row-ferris"));
    await screen.findByText("After navigated failure");
    expect(within(screen.getByTestId("turn-card-1")).getByText("Failure keeps A optimism")).toBeInTheDocument();
    h.unmount();
  });

  it.each(["cancel", "edit"] as const)("ignores a late %s reply after a different session installs metadata", async (operation) => {
    const item = { id: "old-operation", session_id: "session-a", prompt: "Old operation queue", by: "owner", created_at: "now" };
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Original owner" })], queue: [item], is_busy: false }));
    await screen.findByText("Old operation queue");
    let release!: (value: never) => void;
    const pending = new Promise<never>((resolve) => { release = resolve; });
    vi.spyOn(h.api, operation === "cancel" ? "cancelQueuedPrompt" : "updateQueuedPrompt").mockReturnValue(pending);
    if (operation === "edit") {
      fireEvent.click(screen.getByTestId("queued-edit-old-operation"));
      fireEvent.change(screen.getByTestId("queued-edit-input-old-operation"), { target: { value: "Old edit" } });
      fireEvent.click(screen.getByTestId("queued-save-old-operation"));
    } else fireEvent.click(screen.getByTestId("queued-cancel-old-operation"));
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }]);
    h.setRead(async () => response({ session_id: "session-b", turns: [turn({ index: 0, content: "Successor owner" })],
      queue: [{ ...item, id: "new-operation", session_id: "session-b", prompt: "Successor queue" }], is_busy: true })); h.refresh();
    await screen.findByText("Successor queue");
    const readQueue = vi.spyOn(h.api, "getSessionQueue");
    await act(async () => { release({ session_id: "session-a", queue: [], is_busy: false } as never); await pending; });
    expect(readQueue).not.toHaveBeenCalled();
    expect(screen.getByText("Successor queue")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    h.unmount();
  });

  it.each(["cancel", "edit"] as const)("keeps a newer %s observation when an older App transcript completes", async (operation) => {
    const item = { id: "operation-read", session_id: "session-a", prompt: "Original operation queue", by: "owner", created_at: "now" };
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Operation owner history" })], queue: [item], is_busy: false }));
    await screen.findByText("Original operation queue");
    let release!: (value: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    const queue = operation === "cancel" ? [] : [{ ...item, prompt: "Edited operation queue" }];
    vi.spyOn(h.api, operation === "cancel" ? "cancelQueuedPrompt" : "updateQueuedPrompt").mockResolvedValue({ queue: [item], is_busy: false } as never);
    const readQueue = vi.spyOn(h.api, "getSessionQueue").mockResolvedValue({ session_id: "session-a", queue, is_busy: true });
    if (operation === "edit") {
      fireEvent.click(screen.getByTestId("queued-edit-operation-read"));
      fireEvent.change(screen.getByTestId("queued-edit-input-operation-read"), { target: { value: "Edited operation queue" } });
      fireEvent.click(screen.getByTestId("queued-save-operation-read"));
      await screen.findByText("Edited operation queue");
    } else {
      fireEvent.click(screen.getByTestId("queued-cancel-operation-read"));
      await waitFor(() => expect(screen.queryByText("Original operation queue")).toBeNull());
    }
    expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a");
    await act(async () => { release(response({ session_id: "session-a", turns: [turn({ index: 0, content: "Obsolete operation history" })], queue: [item], is_busy: false })); await pending; });
    expect(screen.queryByText("Obsolete operation history")).toBeNull();
    expect(screen.getByText("Operation owner history")).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Busy");
    expect(screen.queryByText("Original operation queue")).toBeNull();
    h.unmount();
  });

  it("keeps a row canceled when the older edit queue GET resolves last", async () => {
    const item = { id: "overlap", session_id: "session-a", prompt: "Queue before edit", by: "owner", created_at: "now" };
    const canceled = { ...item, id: "other-row", prompt: "Queue to cancel" };
    const h = harness(async () => response({ session_id: "session-a",
      turns: [turn({ index: 0, content: "Queue operation history" })], queue: [item, canceled], is_busy: false }));
    await screen.findByText("Queue before edit");
    const edited = { ...item, prompt: "Queue after edit" };
    const oldQueue = deferred<{ session_id: string; queue: typeof item[]; is_busy: boolean }>();
    const readQueue = vi.spyOn(h.api, "getSessionQueue")
      .mockReturnValueOnce(oldQueue.promise)
      .mockResolvedValueOnce({ session_id: "session-a", queue: [edited], is_busy: false });
    vi.spyOn(h.api, "updateQueuedPrompt").mockResolvedValue({ queue: [edited] } as never);
    vi.spyOn(h.api, "cancelQueuedPrompt").mockResolvedValue({ queue: [] } as never);
    fireEvent.click(screen.getByTestId("queued-edit-overlap"));
    fireEvent.change(screen.getByTestId("queued-edit-input-overlap"), { target: { value: edited.prompt } });
    fireEvent.click(screen.getByTestId("queued-save-overlap"));
    await waitFor(() => expect(readQueue).toHaveBeenCalledTimes(1));

    // A transcript can start during the older queue refresh, but its rows
    // must still be superseded by the newer authoritative queue read.
    const staleTranscript = deferred<Response>();
    const read = vi.fn(() => staleTranscript.promise);
    h.setRead(read);
    h.refresh();
    await waitFor(() => expect(read).toHaveBeenCalled());
    fireEvent.click(screen.getByTestId("queued-cancel-other-row"));
    await waitFor(() => expect(readQueue).toHaveBeenCalledTimes(2));
    expect(await screen.findByText(edited.prompt)).toBeInTheDocument();
    await act(async () => {
      oldQueue.resolve({ session_id: "session-a", queue: [edited, canceled], is_busy: true });
      staleTranscript.resolve(response({ session_id: "session-a", turns: [], queue: [edited, canceled], is_busy: true }));
      await Promise.all([oldQueue.promise, staleTranscript.promise]);
    });
    expect(screen.queryByText(canceled.prompt)).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    expect(screen.getByText("Queue operation history")).toBeInTheDocument();
  });

  it("keeps a row canceled when a buffered prompt_sent frame arrives", async () => {
    const canceled = { id: "buffered-cancel", session_id: "session-a", prompt: "Queue to remove", by: "owner", created_at: "now" };
    const h = harness(async () => response({ session_id: "session-a",
      turns: [turn({ index: 0, content: "Buffered frame history" })], queue: [canceled], is_busy: true }));
    await screen.findByText(canceled.prompt);
    vi.spyOn(h.api, "cancelQueuedPrompt").mockResolvedValue({ queue: [] } as never);
    const readQueue = vi.spyOn(h.api, "getSessionQueue").mockResolvedValue({ session_id: "session-a", queue: [], is_busy: false });
    fireEvent.click(screen.getByTestId("queued-cancel-buffered-cancel"));
    await waitFor(() => expect(screen.queryByText(canceled.prompt)).toBeNull());
    expect(readQueue).toHaveBeenCalledOnce();

    // Keep the follow-up read pending so it cannot hide adoption of the obsolete frame.
    const followup = deferred<Response>();
    const read = vi.fn(() => followup.promise);
    h.setRead(read);
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "Buffered optimistic prompt",
      delivered: true, queue: [canceled], is_busy: true });
    await waitFor(() => expect(read).toHaveBeenCalled());
    expect(within(screen.getByTestId("turn-card-1")).getByText("Buffered optimistic prompt")).toBeInTheDocument();
    expect(screen.queryByText(canceled.prompt)).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    await act(async () => {
      followup.resolve(observed("Buffered frame follow-up history"));
      await followup.promise;
    });
  });

  it("refreshes the discovered session when a persona cancel settles before an older transcript", async () => {
    const item = { id: "discovery-cancel", session_id: "session-a", prompt: "Queue before discovery",
      by: "owner", created_at: "now" };
    const h = harness(async () => response({ session_id: "ferris", resolved_session_id: "session-a",
      turns: [turn({ index: 0, content: "Undiscovered session history" })], queue: [item], is_busy: true }),
    { sessionDiscovered: false });
    await screen.findByText(item.prompt);

    const mutation = deferred<Awaited<ReturnType<HubApiClient["cancelQueuedPrompt"]>>>();
    const cancel = vi.spyOn(h.api, "cancelQueuedPrompt").mockReturnValue(mutation.promise);
    const readQueue = vi.spyOn(h.api, "getSessionQueue")
      .mockResolvedValue({ session_id: "session-a", queue: [], is_busy: false });
    fireEvent.click(screen.getByTestId("queued-cancel-discovery-cancel"));
    expect(cancel).toHaveBeenCalledExactlyOnceWith("ferris", item.id);

    const preCancel = deferred<void>();
    const read = vi.fn(async () => {
      await preCancel.promise;
      return response({ session_id: "session-a",
        turns: [turn({ index: 0, content: "Pre-cancel exact transcript" })], queue: [item], is_busy: true });
    });
    h.setRead(read);
    h.setSessions([{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }]);
    h.refresh();
    await waitFor(() => expect(read).toHaveBeenCalledWith(expect.stringContaining("/sessions/session-a/transcript")));

    // No socket notification follows the mutation. The older transcript still carries the row.
    await act(async () => {
      mutation.resolve({ session_id: "session-a", status: "cancelled", prompt_id: item.id, queue: [] });
      await mutation.promise;
    });
    await act(async () => {
      preCancel.resolve();
      await preCancel.promise;
    });
    expect(screen.queryByText(item.prompt)).toBeNull();
    expect(screen.queryByText("Pre-cancel exact transcript")).toBeNull();
    expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a");
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
  });

  it("keeps a queue refresh when discovery promotes the unresolved persona during the read", async () => {
    const item = { id: "pending-discovery", session_id: "session-a", prompt: "Queue before exact read",
      by: "owner", created_at: "now" };
    const h = harness(async () => response({ session_id: "ferris", resolved_session_id: "session-a",
      turns: [turn({ index: 0, content: "Persona before exact read" })], queue: [item], is_busy: true }),
    { sessionDiscovered: false });
    await screen.findByText(item.prompt);
    vi.spyOn(h.api, "cancelQueuedPrompt")
      .mockResolvedValue({ session_id: "session-a", status: "cancelled", prompt_id: item.id, queue: [] });
    const canonicalQueue = deferred<Awaited<ReturnType<HubApiClient["getSessionQueue"]>>>();
    const readQueue = vi.spyOn(h.api, "getSessionQueue").mockReturnValue(canonicalQueue.promise);
    fireEvent.click(screen.getByTestId("queued-cancel-pending-discovery"));
    await waitFor(() => expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a"));

    h.setSessions([{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }]);
    h.setRead(async () => response({ session_id: "session-a",
      turns: [turn({ index: 0, content: "Exact history while queue response is pending" })], queue: [item], is_busy: true }));
    h.refresh();
    await screen.findByText("Exact history while queue response is pending");
    expect(screen.queryByText(item.prompt)).toBeNull();

    const currentItem = { ...item, id: "exact-result", prompt: "Queue from exact read" };
    await act(async () => {
      canonicalQueue.resolve({ session_id: "session-a", queue: [currentItem], is_busy: false });
      await canonicalQueue.promise;
    });
    expect(screen.getByText(currentItem.prompt)).toBeInTheDocument();
    expect(screen.queryByText(item.prompt)).toBeNull();
  });

  it.each(["before the cancel receipt", "during the queue read"] as const)(
    "keeps a newer persona transcript and queue that resolves to another session %s", async (ordering) => {
      const canceled = { id: "prior-persona-row", session_id: "session-a", prompt: "Queue row before persona switch",
        by: "owner", created_at: "now" };
      const priorQueueItem = { ...canceled, id: "prior-queue-result", prompt: "Queue response from the old session" };
      const currentQueueItem = { ...canceled, id: "current-queue-result", session_id: "session-b",
        prompt: "Queue observed in the new session" };
      const h = harness(async () => response({ session_id: "ferris", resolved_session_id: "session-a",
        turns: [turn({ index: 0, content: "Persona transcript from the old session" })],
        queue: [canceled], is_busy: true }), { sessionDiscovered: false });
      await screen.findByText(canceled.prompt);

      const mutation = deferred<Awaited<ReturnType<HubApiClient["cancelQueuedPrompt"]>>>();
      const queueObservation = deferred<Awaited<ReturnType<HubApiClient["getSessionQueue"]>>>();
      const cancel = vi.spyOn(h.api, "cancelQueuedPrompt").mockReturnValue(mutation.promise);
      const readQueue = vi.spyOn(h.api, "getSessionQueue").mockReturnValue(queueObservation.promise);
      fireEvent.click(screen.getByTestId("queued-cancel-prior-persona-row"));
      expect(cancel).toHaveBeenCalledExactlyOnceWith("ferris", canceled.id);
      const finishMutation = () => act(async () => {
        mutation.resolve({ session_id: "session-a", status: "cancelled", prompt_id: canceled.id, queue: [] });
        await mutation.promise;
      });
      if (ordering === "during the queue read") {
        await finishMutation();
        expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a");
      }

      const readCurrentTranscript = vi.fn(async () => response({ session_id: "ferris", resolved_session_id: "session-b",
        turns: [turn({ index: 0, content: "Persona transcript from the new session" })],
        queue: [currentQueueItem], is_busy: false, in_flight_unconfirmed: false }));
      h.setRead(readCurrentTranscript);
      h.refresh();
      await screen.findByText("Persona transcript from the new session");
      expect(readCurrentTranscript).toHaveBeenCalledWith(expect.stringContaining("/sessions/ferris/transcript"));
      expect.soft(screen.queryByText(currentQueueItem.prompt)).toBeInTheDocument();
      expect.soft(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");

      if (ordering === "before the cancel receipt") {
        await finishMutation();
        expect.soft(readQueue).not.toHaveBeenCalled();
      }
      await act(async () => {
        queueObservation.resolve({ session_id: "session-a", queue: [priorQueueItem],
          is_busy: true, in_flight_unconfirmed: true });
        await queueObservation.promise;
      });
      expect(screen.getByText("Persona transcript from the new session")).toBeInTheDocument();
      expect.soft(screen.queryByText(priorQueueItem.prompt)).toBeNull();
      expect.soft(screen.queryByText(currentQueueItem.prompt)).toBeInTheDocument();
      expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    },
  );

  it.each(["session-a", "session-b"])("verifies the queue response from %s after an unresolved persona cancel", async (responseSession) => {
    const item = { id: "unresolved-cancel", session_id: "session-a", prompt: "Unresolved persona queue",
      by: "owner", created_at: "now" };
    // The selection read can show the queue while the startup transcript read is still pending.
    let h!: ReturnType<typeof harness>;
    await act(async () => {
      h = harness(async () => response({ session_id: "ferris", resolved_session_id: "session-a",
        turns: [turn({ index: 0, content: "Unresolved owner history" })], queue: [item], is_busy: true }),
      { sessionDiscovered: false });
    });
    expect(screen.getByText(item.prompt)).toBeInTheDocument();
    vi.spyOn(h.api, "cancelQueuedPrompt")
      .mockResolvedValue({ session_id: "session-a", status: "cancelled", prompt_id: item.id, queue: [] });
    const replacement = { ...item, id: "new-row", session_id: responseSession, prompt: "Queue response row" };
    const readQueue = vi.spyOn(h.api, "getSessionQueue")
      .mockResolvedValue({ session_id: responseSession, queue: [replacement], is_busy: true });
    const fallback = vi.fn(async () => response({ session_id: "ferris", resolved_session_id: "session-a",
      turns: [turn({ index: 0, content: "Recovered persona history" })], queue: [], is_busy: false }));
    h.setRead(fallback);

    fireEvent.click(screen.getByTestId("queued-cancel-unresolved-cancel"));
    if (responseSession === "session-a") {
      await screen.findByText(replacement.prompt);
      expect(fallback).not.toHaveBeenCalled();
    } else {
      await screen.findByText("Recovered persona history");
      expect(fallback).toHaveBeenCalledWith(expect.stringContaining("/sessions/ferris/transcript"));
      expect(screen.queryByText(replacement.prompt)).toBeNull();
    }
    expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a");
    expect(screen.queryByText(item.prompt)).toBeNull();
  });

  it.each(["cancel", "edit"] as const)("fences a buffered exact-session frame after a persona-targeted %s", async (operation) => {
    const item = { id: "alias-mutation", session_id: "session-a", prompt: "Old alias queue", by: "owner", created_at: "now" };
    const updated = { ...item, prompt: "Edited alias queue" };
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Persona history" })],
      queue: [item], is_busy: false }), { sessionDiscovered: false });
    await screen.findByText(item.prompt);
    const mutation = deferred<{
      session_id: string; status: string; prompt_id: string; queue: typeof item[]; queued_prompt: typeof item;
    }>();
    const cancel = vi.spyOn(h.api, "cancelQueuedPrompt").mockReturnValue(mutation.promise);
    const edit = vi.spyOn(h.api, "updateQueuedPrompt").mockReturnValue(mutation.promise);
    if (operation === "cancel") {
      fireEvent.click(screen.getByTestId("queued-cancel-alias-mutation"));
      expect(cancel).toHaveBeenCalledExactlyOnceWith("ferris", item.id);
    } else {
      fireEvent.click(screen.getByTestId("queued-edit-alias-mutation"));
      fireEvent.change(screen.getByTestId("queued-edit-input-alias-mutation"), { target: { value: updated.prompt } });
      fireEvent.click(screen.getByTestId("queued-save-alias-mutation"));
      expect(edit).toHaveBeenCalledExactlyOnceWith("ferris", item.id, updated.prompt);
    }

    const queue = operation === "edit" ? [updated] : [];
    const readQueue = vi.spyOn(h.api, "getSessionQueue")
      .mockResolvedValue({ session_id: "session-a", queue, is_busy: false });
    h.setSessions([{ id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" }]);
    h.setRead(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Discovered session history" })],
      queue, is_busy: false }));
    h.refresh();
    await screen.findByText("Discovered session history");
    await act(async () => {
      mutation.resolve({ session_id: "session-a", status: "ok", prompt_id: item.id, queue: [item], queued_prompt: updated });
      await mutation.promise;
    });
    expect(readQueue).toHaveBeenCalledExactlyOnceWith("session-a");

    if (operation === "edit") {
      fireEvent.click(screen.getByTestId("queued-edit-cancel-alias-mutation"));
      expect(screen.getByText(updated.prompt)).toBeInTheDocument();
    }

    const followup = deferred<Response>();
    const read = vi.fn(() => followup.promise);
    h.setRead(read);
    h.refresh({ session_id: "session-a", persona: "ferris", effective_body: "Buffered alias prompt",
      delivered: true, queue: [item], is_busy: true });
    await waitFor(() => expect(read).toHaveBeenCalled());
    expect(within(screen.getByTestId("turn-card-1")).getByText("Buffered alias prompt")).toBeInTheDocument();
    expect(screen.queryByText(item.prompt)).toBeNull();
    if (operation === "edit") expect(screen.getByText(updated.prompt)).toBeInTheDocument();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    await act(async () => {
      followup.resolve(observed("Exact session follow-up history"));
      await followup.promise;
    });
  });

  it.each(["ordinary send", "send now"])("keeps a row canceled when its old %s receipt arrives late", async (action) => {
    const canceled = { id: "cancel-receipt", session_id: "session-a", prompt: "Queue to remove", by: "owner", created_at: "now" };
    const sending = { ...canceled, id: "send-receipt", prompt: "Queued send now" };
    const h = harness(async () => response({ session_id: "session-a",
      turns: [turn({ index: 0, content: "Receipt fixture history" })],
      queue: action === "ordinary send" ? [canceled] : [sending, canceled], is_busy: true }));
    await screen.findByText(canceled.prompt);
    const receipt = deferred<PromptResponse>();
    const send = action === "ordinary send"
      ? vi.spyOn(h.api, "sendSessionPrompt").mockReturnValue(receipt.promise)
      : vi.spyOn(h.api, "sendQueuedPromptNow").mockReturnValue(receipt.promise);
    vi.spyOn(h.api, "cancelQueuedPrompt").mockResolvedValue({ queue: [] } as never);
    vi.spyOn(h.api, "getSessionQueue").mockResolvedValue({ session_id: "session-a", queue: [], is_busy: false });

    if (action === "ordinary send") {
      fireEvent.change(screen.getByLabelText("Message"), { target: { value: "Ordinary outgoing prompt" } });
      fireEvent.click(screen.getByRole("button", { name: "Send Message" }));
    } else {
      fireEvent.click(screen.getByTestId("queued-send-now-send-receipt"));
    }
    await waitFor(() => expect(send).toHaveBeenCalledOnce());
    fireEvent.click(screen.getByTestId("queued-cancel-cancel-receipt"));
    await waitFor(() => expect(screen.queryByText(canceled.prompt)).toBeNull());

    const followup = deferred<Response>();
    const read = vi.fn(() => followup.promise);
    h.setRead(read);
    await act(async () => {
      receipt.resolve({ status: "sent", session_id: "session-a", delivered: true, queue: [canceled], is_busy: true });
      await receipt.promise;
    });
    await waitFor(() => expect(read).toHaveBeenCalled());
    expect(screen.queryByText(canceled.prompt)).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    await act(async () => {
      followup.resolve(observed("Receipt fixture follow-up history"));
      await followup.promise;
    });
  });

  it.each(["partial send", "empty send", "partial event", "empty event"] as const)("does not relabel predecessor metadata after an unavailable successor and %s", async (operation) => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Rich predecessor" })], is_busy: true,
      queue: [{ id: "predecessor", session_id: "session-a", prompt: "Predecessor queue", by: "owner", created_at: "now" }],
      context_usage: { used_tokens: 190000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "Predecessor quota exhausted" } }));
    await screen.findByText("Rich predecessor");
    expect(screen.getByTestId("quota-exhausted-toolbar-pill")).toBeInTheDocument();
    h.setSessions([{ id: "session-b", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t2" }]);
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503)); h.refresh();
    await screen.findByText("History unavailable");
    if (operation === "partial send" || operation === "empty send") {
      vi.spyOn(h.api, "sendSessionPrompt").mockResolvedValue({ session_id: "session-b", delivered: true, queued: false, ...(operation === "partial send" ? { is_busy: false } : {}) } as never);
      fireEvent.change(screen.getByLabelText("Message"), { target: { value: "Successor send" } });
      fireEvent.click(screen.getByRole("button", { name: /Send Message/i }));
      await screen.findByText("Successor send");
    } else h.refresh({ session_id: "session-b", persona: "ferris", delivered: false, ...(operation === "partial event" ? { is_busy: false } : {}) });
    await act(async () => {});
    expect(screen.queryByText("Predecessor queue")).toBeNull();
    expect(screen.queryByTestId("quota-exhausted-toolbar-pill")).toBeNull();
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    expect(screen.getByTestId("context-level-text")).not.toHaveTextContent("190k");
    expect(screen.queryByTestId("context-max")).toBeNull();
    expect(screen.getByText("History unavailable")).toBeInTheDocument();
    h.unmount();
  });

  it("preserves metadata installed for the current owner while its partial send reply was pending", async () => {
    const h = harness(async () => response({ code: "transcript_unavailable" }, 503));
    await screen.findByText("History unavailable");
    let release!: (value: never) => void;
    const pending = new Promise<never>((resolve) => { release = resolve; });
    vi.spyOn(h.api, "sendSessionPrompt").mockReturnValue(pending);
    fireEvent.change(screen.getByLabelText("Message"), { target: { value: "Pending partial send" } });
    fireEvent.click(screen.getByRole("button", { name: /Send Message/i }));
    h.setRead(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Current owner observation" })],
      queue: [{ id: "current", session_id: "session-a", prompt: "Current owner queue", by: "owner", created_at: "now" }], is_busy: true,
      context_usage: { used_tokens: 50000, max_tokens: 200000 }, quota_usage: { exhausted_reason: "Current owner quota" } })); h.refresh();
    await screen.findByText("Current owner observation");
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    await act(async () => { release({ session_id: "session-a", delivered: true, queued: false, is_busy: false } as never); await pending; });
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.getByText("Current owner queue")).toBeInTheDocument();
    expect(screen.getByTestId("quota-exhausted-toolbar-pill")).toHaveTextContent("Current owner quota");
    expect(screen.getByTestId("session-busy-badge")).toHaveTextContent("Idle");
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    expect(screen.getByTestId("context-max")).toHaveTextContent("200k");
    expect(screen.getByTestId("context-level-text")).toHaveTextContent("50k");
    h.unmount();
  });

  it("allows a new client's reads while the old client's reset is pending", async () => {
    const h = harness(); await screen.findByText("Last good history");
    let release!: (result: never) => void;
    const pending = new Promise<never>((resolve) => { release = resolve; });
    const clear = vi.spyOn(h.api, "clearSession").mockImplementation(() => pending);
    fireEvent.click(screen.getByTestId("agent-settings-btn-ferris"));
    fireEvent.click(screen.getByTestId("open-clear-reforge-modal-btn"));
    fireEvent.click(screen.getByTestId("clear-modal-clear-btn"));
    await waitFor(() => expect(clear).toHaveBeenCalledOnce());
    h.setRead(async () => observed("New client history"));
    const nextApi = new HubApiClient({ fetchImpl: h.fetchImpl as typeof fetch });
    h.rerender(<App apiClient={nextApi} wsClient={h.ws} />);
    expect(screen.queryByText("Last good history")).toBeNull();
    await screen.findByText("New client history");
    await act(async () => { release({ ok: true } as never); await pending; });
    expect(screen.getByText("New client history")).toBeInTheDocument();
    h.unmount();
  });

  it("rejects a pre-send transcript after a newer refused queue observation", async () => {
    const item = { id: "pre-send-read", session_id: "session-a", prompt: "Guarded queued prompt", by: "owner", created_at: "now" };
    const initial = () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Queue owner history" })], queue: [item], is_busy: false });
    const h = harness(async () => initial());
    await screen.findByText("Queue owner history");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    vi.spyOn(h.api, "sendQueuedPromptNow").mockResolvedValue({ delivered: false, delivery_stage: "refused", delivery_error: "Queue refused",
      queue: [{ ...item, delivery_state: "refused" }] } as never);
    fireEvent.click(screen.getByTestId("queued-send-now-pre-send-read"));
    await screen.findByText("Queue refused");
    expect(screen.getByTestId("queued-send-now-pre-send-read")).toBeDisabled();
    await act(async () => { release(initial()); await pending; });
    expect(screen.getByTestId("queued-send-now-pre-send-read")).toBeDisabled();
    expect(screen.getByText("Queue owner history")).toBeInTheDocument();
    h.unmount();
  });

  it.each(["client", "token"] as const)("releases retired refresh coordination on automatic %s change", async (change) => {
    const h = harness(); await screen.findByText("Last good history");
    let releaseOld!: (result: Response) => void;
    const oldPending = new Promise<Response>((resolve) => { releaseOld = resolve; });
    let oldStarted = false;
    h.setRead(async () => { oldStarted = true; return oldPending; }); h.refresh();
    await waitFor(() => expect(oldStarted).toBe(true));
    h.setRead(async () => observed("New authority poll"));
    const nextApi = change === "client" ? new HubApiClient({ fetchImpl: h.fetchImpl as typeof fetch }) : h.api;
    if (change === "token") nextApi.setToken("replacement-token");
    h.rerender(<App apiClient={nextApi} wsClient={h.ws} />);
    h.refresh();
    await screen.findByText("New authority poll");
    expect(screen.queryByText("Last good history")).toBeNull();

    let releaseNew!: (result: Response) => void;
    const newPending = new Promise<Response>((resolve) => { releaseNew = resolve; });
    let newStarted = false;
    h.setRead(async () => { newStarted = true; return newPending; }); h.refresh();
    await waitFor(() => expect(newStarted).toBe(true));
    h.setRead(async () => observed("Trailing current authority")); h.refresh();
    await act(async () => { releaseOld(observed("Retired authority secret")); await oldPending; });
    expect(screen.queryByText("Retired authority secret")).toBeNull();
    expect(screen.queryByText("Trailing current authority")).toBeNull();
    expect(screen.getByText("New authority poll")).toBeInTheDocument();
    await act(async () => { releaseNew(observed("Current pending result")); await newPending; });
    await screen.findByText("Trailing current authority");
    h.unmount();
  });

  it.each([
    ["null tool call", { tool_calls: [null] }],
    ["invalid tool name", { tool_calls: [{ name: 9 }] }],
    ["invalid timestamp", { created_at: 42 }],
  ])("treats foreground %s as unavailable and preserves last good history", async (_name, malformed) => {
    const h = harness(); await screen.findByText("Last good history");
    h.setRead(async () => response({ session_id: "session-a", turns: [{ index: 8, role: "assistant", content: "Malformed foreground", ...malformed }], queue: [], is_busy: false }));
    h.refresh();
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.getByText("Last good history")).toBeInTheDocument();
    expect(screen.queryByText("Malformed foreground")).toBeNull();
    h.unmount();
  });

  it("shows unavailable for initial malformed nested history without inventing empty history", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [{ index: 1, role: "assistant", content: "Malformed initial", tool_calls: [null] }] }));
    await screen.findByText("History unavailable");
    expect(screen.queryByTestId("chat-empty-state")).toBeNull();
    expect(screen.queryByText("Malformed initial")).toBeNull();
    h.unmount();
  });

  it.each([
    ["null tool call", { tool_calls: [null] }],
    ["invalid timestamp", { created_at: 42 }],
  ])("rejects background %s before caching badges or metadata", async (_name, malformed) => {
    window.localStorage.setItem(LAST_SEEN_ASSISTANT_TURN_STORAGE_KEY, JSON.stringify({ jarvis: 0 }));
    let backgroundRead = 0;
    let invalid = false;
    const h = harness(async (target) => {
      if (!target.includes("jarvis-session")) return observed("Last good history");
      backgroundRead++;
      return response({ session_id: "jarvis-session", turns: invalid
        ? [turn({ index: 1, content: "Good background" }), { index: 8, role: "assistant", content: "Malformed background", ...malformed }]
        : [turn({ index: 1, content: "Good background" })], is_busy: invalid, is_working: true, in_flight_unconfirmed: true,
        context_usage: { used_tokens: invalid ? 199999 : 1000, max_tokens: 200000 } });
    });
    const main = { id: "session-a", source: "route", adapter: "claude", persona: "ferris", status: "active", updated_at: "t1" };
    h.setSessions([main, { ...main, id: "jarvis-session", persona: "jarvis" }]);
    await screen.findByText("Last good history");
    await waitFor(() => expect(screen.getByTestId("unread-badge-jarvis")).toHaveTextContent("1"));
    expect(screen.getByTestId("context-ring-jarvis")).toHaveAttribute("data-percent", "1");
    expect(screen.getByTestId("activity-tag-jarvis")).toHaveAttribute("data-activity", "working");
    invalid = true;
    h.setSessions([main, { ...main, id: "jarvis-session", persona: "jarvis", updated_at: "t2" }]); h.refresh();
    await waitFor(() => expect(backgroundRead).toBeGreaterThan(1));
    await act(async () => {});
    expect(screen.getByTestId("unread-badge-jarvis")).toHaveTextContent("1");
    expect(screen.getByTestId("context-ring-jarvis")).toHaveAttribute("data-percent", "1");
    expect(screen.getByTestId("activity-tag-jarvis")).not.toHaveAttribute("data-activity", "working");
    // Invalid observations must not stamp the cache as successfully read: retry the same stamp.
    invalid = false; h.refresh();
    await waitFor(() => expect(backgroundRead).toBeGreaterThan(2));
    expect(screen.getByTestId("activity-tag-jarvis")).toHaveAttribute("data-activity", "working");
    h.unmount();
  });

  it("keeps matching prompt_sent holds and busy metadata when a pre-event read finishes", async () => {
    const h = harness(async () => response({ session_id: "session-a", turns: [turn({ index: 0, content: "Event owner history" })], queue: [], is_busy: false,
      context_usage: { used_tokens: 100000, max_tokens: 200000 } }));
    await screen.findByText("Event owner history");
    expect(screen.getByTestId("context-ring-ferris")).toHaveAttribute("data-percent", "50");
    let release!: (result: Response) => void;
    const pending = new Promise<Response>((resolve) => { release = resolve; });
    let started = false;
    h.setRead(async () => { started = true; return pending; }); h.refresh();
    await waitFor(() => expect(started).toBe(true));
    h.setRead(async () => response({ code: "transcript_unavailable" }, 503));
    h.refresh({ session_id: "session-a", persona: "ferris", delivered: false, is_busy: true,
      queue: [{ id: "event-held", session_id: "session-a", prompt: "Event held queue", by: "owner", created_at: "now", delivery_state: "unconfirmed" }] });
    await screen.findByText("Event held queue");
    expect(screen.getByTestId("queued-send-now-event-held")).toBeDisabled();
    await act(async () => { release(response({ session_id: "session-a", turns: [turn({ index: 9, content: "Obsolete event predecessor" })], queue: [], is_busy: false,
      context_usage: { used_tokens: 199999, max_tokens: 200000 } })); await pending; });
    await screen.findByText("History refresh unavailable; showing last loaded history");
    expect(screen.getByText("Event held queue")).toBeInTheDocument();
    expect(screen.getByTestId("queued-send-now-event-held")).toBeDisabled();
    expect(screen.getByTestId("session-busy-badge")).toBeInTheDocument();
    expect(screen.getByTestId("context-ring-ferris")).toHaveAttribute("data-percent", "50");
    expect(screen.queryByText("Obsolete event predecessor")).toBeNull();
    expect(screen.getByText("Event owner history")).toBeInTheDocument();
    h.unmount();
  });

  it("anchors optimistic prompts to the tight 2s skew window when accepted_at is returned by sendSessionPrompt or prompt_sent", async () => {
    const baseMs = Date.now() - 15_000;
    const firstYesIso = new Date(baseMs).toISOString();
    const secondYesAcceptedIso = new Date(baseMs + 10_000).toISOString();
    const h = harness(async () =>
      response({
        session_id: "session-a",
        turns: [
          turn({ index: 0, role: "user", content: "yes", created_at: firstYesIso }),
          turn({ index: 1, role: "assistant", content: "Proceed with step 2?", created_at: new Date(baseMs + 5_000).toISOString() }),
        ],
        queue: [],
        is_busy: true,
      }),
    );
    await screen.findByText("Proceed with step 2?");

    vi.spyOn(h.api, "sendSessionPrompt").mockResolvedValue({
      session_id: "session-a",
      delivered: true,
      queued: false,
      effective_body: "yes",
      accepted_at: secondYesAcceptedIso,
      is_busy: true,
    } as never);

    fireEvent.change(screen.getByLabelText("Message"), { target: { value: "yes" } });
    fireEvent.click(screen.getByRole("button", { name: /Send Message/i }));

    await waitFor(() => {
      expect(within(screen.getByTestId("turn-card-2")).getByText("yes")).toBeInTheDocument();
    });

    // Trigger another transcript refresh before the second "yes" flushes to disk:
    // because accepted_at anchored the prompt to a 2s window, the 10s-earlier on-disk "yes" does not prune it.
    h.refresh();
    await waitFor(() => {
      expect(within(screen.getByTestId("turn-card-2")).getByText("yes")).toBeInTheDocument();
    });

    // Once the second "yes" lands on disk during delivery (created_at at baseMs + 11_000, 1s after
    // pre-dispatch accepted_at at baseMs + 10_000, even if delivery finished 5s later at baseMs + 16_000),
    // it matches and prunes the second optimistic "yes" without duplication; a third "yes" arriving at
    // baseMs + 20_000 via prompt_sent with accepted_at stays visible as turn-card-4:
    const secondYesDiskCreatedIso = new Date(baseMs + 11_000).toISOString();
    const thirdYesAcceptedIso = new Date(baseMs + 20_000).toISOString();
    h.setRead(async () =>
      response({
        session_id: "session-a",
        turns: [
          turn({ index: 0, role: "user", content: "yes", created_at: firstYesIso }),
          turn({ index: 1, role: "assistant", content: "Proceed with step 2?", created_at: new Date(baseMs + 5_000).toISOString() }),
          turn({ index: 2, role: "user", content: "yes", created_at: secondYesDiskCreatedIso }),
          turn({ index: 3, role: "assistant", content: "Proceed with step 3?", created_at: new Date(baseMs + 16_000).toISOString() }),
        ],
        queue: [],
        is_busy: true,
      }),
    );
    h.refresh({
      session_id: "session-a",
      persona: "ferris",
      effective_body: "yes",
      delivered: true,
      accepted_at: thirdYesAcceptedIso,
    });
    await waitFor(() => {
      expect(within(screen.getByTestId("turn-card-3")).getByText("Proceed with step 3?")).toBeInTheDocument();
      expect(within(screen.getByTestId("turn-card-4")).getByText("yes")).toBeInTheDocument();
      expect(screen.queryByTestId("turn-card-5")).toBeNull();
    });
    h.unmount();
  });

});
