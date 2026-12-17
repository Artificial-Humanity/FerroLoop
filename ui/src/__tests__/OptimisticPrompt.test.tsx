import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import React from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { ALWAYS_SEND_NOW_STORAGE_KEY, ChatPane, DRAFT_STORAGE_PREFIX, sessionDeliveryReceipts, sessionDraftMemory, sessionSendErrors } from "../components/ChatPane";
import type { PromptResponse, TranscriptTurn } from "../types/api";
import { HubApiClient } from "../api/client";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: Error) => void;
  const promise = new Promise<T>((ok, fail) => { resolve = ok; reject = fail; });
  return { promise, resolve, reject };
}
const turn = (content: string, index = 0): TranscriptTurn => ({ index, role: "user", content, thinking: null, tool_calls: [] });
const input = () => screen.getByPlaceholderText(/Send a message/i) as HTMLTextAreaElement;
const send = () => fireEvent.click(screen.getByRole("button", { name: /^Send Message$/i }));
const props = (handler: () => Promise<unknown>) => ({ agentName: "alpha", sessionId: "a", turns: [] as TranscriptTurn[], onSendPrompt: handler });
const directHold: PromptResponse = {
  session_id: "a", status: "sent", delivered: false, queued: false, delivery_stage: "held",
};

beforeEach(() => {
  sessionDeliveryReceipts.clear();
  sessionDraftMemory.clear();
  sessionSendErrors.clear();
  window.localStorage.clear();
});
describe("optimistic prompt submission", () => {
  it("keeps an in-flight turn and prevents a duplicate after remount", async () => {
    const pending = deferred<unknown>();
    const handler = vi.fn(() => pending.promise);
    const first = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
    fireEvent.change(input(), { target: { value: "first" } });
    send();
    first.unmount();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
    expect(within(screen.getByTestId("optimistic-user-turn")).getByText("Sending...")).toBeInTheDocument();
    fireEvent.change(input(), { target: { value: "second" } });
    fireEvent.keyDown(input(), { key: "Enter" });
    expect(handler).toHaveBeenCalledTimes(1);
    await act(async () => { pending.resolve({ status: "sent", delivered: true }); await pending.promise; });
  });
  it("explains an unconfirmed send and offers queued work for deliberate send", async () => {
    const onSendQueuedNow = vi.fn(async () => ({ session_id: "a", delivered: true }));
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => Promise.resolve())} inFlightUnconfirmed queue={[{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now" }]} onSendQueuedNow={onSendQueuedNow} />);
    expect(screen.getByText(/Previous send could not be confirmed/)).toBeInTheDocument();
    expect(screen.getByText(/Check the session before sending queued messages/)).toBeInTheDocument();
    const warning = screen.getByText(/Previous send could not be confirmed/);
    expect(warning).toHaveAttribute("role", "status");
    expect(warning).toHaveClass("fd-composer-unconfirmed-warning");
    expect(warning.textContent).toContain("Send Now sends that item immediately and may overlap the previous turn.");
    await act(async () => fireEvent.click(screen.getByTestId("queued-send-now-q1")));
    expect(onSendQueuedNow).toHaveBeenCalledWith("q1");
  });
  it("fences a lost Claude Send Now reply only in the dispatched Hub session and authentication", async () => {
    const target = "claude-queue-original";
    const item = { id: "claude-queue-retry", session_id: target, prompt: "Send once", by: "owner", created_at: "now" };
    const receipt = deferred<PromptResponse>();
    const sendNow = vi.fn(() => receipt.promise);
    const client = new HubApiClient({ baseUrl: "https://first.example", fetchImpl: async () => new Response("{}") });
    const otherHub = new HubApiClient({ baseUrl: "https://second.example", fetchImpl: async () => new Response("{}") });
    const pane = (login: string, sessionId: string, apiClient = client) =>
      <ChatPane authority={{ tier: "owner", login }} sessionId={sessionId} adapter="claude" turns={[]}
        queue={[{ ...item, session_id: sessionId }]} apiClient={apiClient} onSendQueuedNow={sendNow} />;
    const button = () => screen.getByTestId(`queued-send-now-${item.id}`);
    const { rerender } = render(pane("first-owner", target));

    fireEvent.click(button());
    rerender(pane("first-owner", "claude-queue-other"));
    await act(async () => { receipt.reject(new TypeError("Lost HTTP reply")); });
    expect(button()).toBeEnabled();
    expect(screen.queryByText(/Delivery unconfirmed/)).toBeNull();

    rerender(pane("first-owner", target));
    expect(screen.getByText(/Delivery unconfirmed/)).toBeVisible();
    expect(screen.getByTestId(`queued-diagnostics-${item.id}`)).toHaveTextContent("Unconfirmed.");
    expect(button()).toBeDisabled();
    fireEvent.click(button());
    expect(sendNow).toHaveBeenCalledOnce();
    rerender(pane("first-owner", target, otherHub));
    expect(button()).toBeEnabled();
    rerender(pane("second-owner", target));
    expect(button()).toBeEnabled();
  });

  it("ignores a lost Send Now receipt after the same cookie owner pairs again", async () => {
    const target = "cookie-queue-target";
    const receipt = deferred<PromptResponse>();
    const sendNow = vi.fn(() => receipt.promise);
    const client = new HubApiClient({ fetchImpl: async () => new Response("{}") });
    const item = { id: "cookie-queue", session_id: target, prompt: "New owner login uses the same name", by: "owner", created_at: "now" };
    let authEpoch = 1;
    const pane = () => <ChatPane authority={{ tier: "owner", login: "owner" }} sessionId={target}
      adapter="claude" turns={[]} queue={[item]} apiClient={client}
      getPromptAuthEpoch={() => authEpoch} onSendQueuedNow={sendNow} />;
    const { rerender } = render(pane());
    fireEvent.click(screen.getByTestId("queued-send-now-cookie-queue"));
    expect(sendNow).toHaveBeenCalledOnce();
    authEpoch++;
    rerender(pane());
    await act(async () => { receipt.reject(new TypeError("Lost reply from the first login")); });
    expect(screen.getByTestId("queued-send-now-cookie-queue")).toBeEnabled();
    expect(screen.queryByText(/Delivery unconfirmed/)).toBeNull();
  });

  it("keeps the exact queue fence when the chat remounts within the same App authentication", async () => {
    const target = "remounted-queue-target";
    const client = new HubApiClient({ fetchImpl: async () => new Response("{}") });
    const item = { id: "remounted-queue", session_id: target, prompt: "Do not retry automatically", by: "owner", created_at: "now" };
    const sendNow = vi.fn(async () => { throw new TypeError("Lost HTTP reply"); });
    const pane = (authority?: { tier: "owner"; login: string }) => <ChatPane authority={authority} sessionId={target}
      adapter="claude" turns={[]} queue={[item]} apiClient={client} onSendQueuedNow={sendNow}
      getPromptAuthEpoch={() => 4} />;
    const owner = { tier: "owner", login: "owner" } as const;
    const { rerender, unmount } = render(pane());
    rerender(pane(owner));
    fireEvent.click(screen.getByTestId("queued-send-now-remounted-queue"));
    await waitFor(() => expect(screen.getByTestId("queued-send-now-remounted-queue")).toBeDisabled());
    unmount();
    render(pane(owner));
    expect(screen.getByTestId("queued-send-now-remounted-queue")).toBeDisabled();
    expect(screen.getByText(/Delivery unconfirmed/)).toBeVisible();
  });

  it("does not report an old composer receipt after a same-owner cookie re-pair", async () => {
    const receipt = deferred<PromptResponse>();
    const onSendPrompt = vi.fn(() => receipt.promise);
    const client = new HubApiClient({ fetchImpl: async () => new Response("{}") });
    let authEpoch = 1;
    const pane = () => <ChatPane authority={{ tier: "owner", login: "owner" }} sessionId="cookie-composer"
      adapter="codex" turns={[]} apiClient={client} getPromptAuthEpoch={() => authEpoch} onSendPrompt={onSendPrompt} />;
    const { rerender } = render(pane());
    fireEvent.change(input(), { target: { value: "First login's prompt" } });
    send();
    expect(onSendPrompt).toHaveBeenCalledOnce();
    authEpoch++;
    rerender(pane());
    await act(async () => receipt.resolve({
      session_id: "cookie-composer", delivery_stage: "app_server_accepted", delivered: true,
    }));
    expect(screen.queryByText(/Codex app server accepted the submission/)).toBeNull();
  });

  it.each([false, true])("rejects a direct receipt for a different session (queued=%s)", async (queued) => {
    const target = queued ? "direct-queue-session" : "direct-composer-session";
    window.localStorage.setItem(ALWAYS_SEND_NOW_STORAGE_KEY, "true");
    const item = { id: "direct-receipt-row", session_id: target, prompt: "Original queued prompt", by: "owner", created_at: "now" };
    const client = new HubApiClient({ fetchImpl: async () => new Response("{}") });
    vi.spyOn(client, "getSessionTranscript").mockResolvedValue({
      session_id: target, turns: [], queue: queued ? [item] : [], is_busy: false,
    });
    const reply: PromptResponse = {
      session_id: "foreign-receipt-session", delivered: true, delivery_stage: "transport_accepted",
      effective_body: "Wrong receipt turn", is_busy: true,
      queue: [{ ...item, id: "foreign-queue", prompt: "Wrong receipt queue" }],
    };
    const submit = queued
      ? vi.spyOn(client, "sendQueuedPromptNow").mockResolvedValue(reply)
      : vi.spyOn(client, "sendSessionPrompt").mockResolvedValue(reply);
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} sessionId={target} adapter="codex" apiClient={client} />);
    if (queued) {
      fireEvent.click(await screen.findByTestId(`queued-send-now-${item.id}`));
    } else {
      fireEvent.change(input(), { target: { value: "Submit this text" } });
      send();
    }
    await waitFor(() => expect(screen.getAllByText(/Delivery unconfirmed/).length).toBeGreaterThan(0));
    expect(submit).toHaveBeenCalledOnce();
    expect(screen.queryByText("Wrong receipt turn")).toBeNull();
    expect(screen.queryByText("Wrong receipt queue")).toBeNull();
    if (queued) expect(screen.getByTestId(`queued-send-now-${item.id}`)).toBeDisabled();
  });

  it("shows failed queued delivery without adding a sent turn", async () => {
    const handler = vi.fn(async () => ({ delivered: false, delivery_error: "delivery uncertain" }));
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => Promise.resolve())} inFlightUnconfirmed queue={[{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now" }]} onSendQueuedNow={handler} />);
    fireEvent.click(screen.getByTestId("queued-send-now-q1"));
    expect(await screen.findByText("delivery uncertain")).toBeInTheDocument();
    expect(screen.getByTestId("queued-prompt-item-q1")).toBeInTheDocument();
    expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
  });
  it("shows a direct API queued delivery failure without a phantom turn", async () => {
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/send-now")) return new Response(JSON.stringify({ delivered: false, delivery_error: "receiver unavailable", queue: [{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now", delivery_state: "pending" }] }), { status: 200 });
      return new Response(JSON.stringify({ turns: [], queue: [] }), { status: 200 });
    });
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as unknown as typeof fetch });
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} agentName="alpha" sessionId="a" turns={[]} apiClient={apiClient} queue={[{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now" }]} />);
    fireEvent.click(screen.getByTestId("queued-send-now-q1"));
    expect(await screen.findByText("receiver unavailable")).toBeInTheDocument();
    expect(screen.getByTestId("queued-prompt-item-q1")).toBeInTheDocument();
    expect(screen.queryByTestId("turn-card-0")).toBeNull();
  });
  it("holds a refused queued item from the standalone API response without resending or replacing the draft", async () => {
    const item = { id: "held-q", session_id: "held-session", prompt: "held queued prompt", by: "owner", created_at: "now" };
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      const sent = init?.method === "POST";
      return new Response(JSON.stringify(sent
        ? { delivered: false, delivery_stage: "refused", delivery_error: "receiver refused", effective_body: item.prompt,
            queue: [{ ...item, delivery_state: "refused", delivery_error: "receiver refused" }], is_busy: false }
        : { turns: [], queue: [item], is_busy: true }), { status: 200 });
    });
    const apiClient = new HubApiClient({ fetchImpl: fetchImpl as typeof fetch });
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} agentName="alpha" sessionId="held-session" apiClient={apiClient} />);
    fireEvent.click(await screen.findByTestId("queued-send-now-held-q"));
    fireEvent.change(input(), { target: { value: "keep my draft" } });
    expect(await screen.findByText(/Delivery refused/)).toBeInTheDocument();
    expect(screen.getByText("Idle")).toBeInTheDocument();
    expect(screen.getByTestId("queued-send-now-held-q")).toBeDisabled();
    expect(screen.getByTestId("queued-edit-held-q")).toBeDisabled();
    expect(screen.getByTestId("queued-cancel-held-q")).toBeEnabled();
    expect(screen.getByTestId("queued-cancel-held-q")).toBeVisible();
    expect(screen.getByRole("alert")).toHaveTextContent("receiver refused");
    expect(screen.queryByTestId("turn-card-0")).toBeNull();
    expect(input()).toHaveValue("keep my draft");
    fireEvent.click(screen.getByTestId("queued-send-now-held-q"));
    expect(fetchImpl.mock.calls.filter(([, init]) => init?.method === "POST")).toHaveLength(1);
  });
  it.each([false, true])("keeps a deferred queued refusal error on its submitted target (API=%s)", async (useApi) => {
    const pending = deferred<unknown>();
    const item = { id: "target-q", session_id: "submitted", prompt: "queued prompt", by: "owner", created_at: "now" };
    const apiClient = new HubApiClient({ fetchImpl: (async (_input: RequestInfo | URL, init?: RequestInit) =>
      new Response(JSON.stringify(init?.method === "POST" ? await pending.promise : { turns: [], queue: [item], is_busy: false }), { status: 200 })) as typeof fetch });
    const pane = (target: string) => <ChatPane authority={{ tier: "owner", login: "owner" }} agentName="alpha" sessionId={target}
      {...(useApi ? { apiClient } : { turns: [], queue: [item], onSendQueuedNow: () => pending.promise })} />;
    const view = render(pane("submitted"));
    fireEvent.click(await screen.findByTestId("queued-send-now-target-q"));
    view.rerender(pane("selected-other"));
    await act(async () => {});
    fireEvent.change(input(), { target: { value: "other draft" } });
    await act(async () => { pending.resolve({ delivered: false, delivery_stage: "refused", delivery_error: "submitted target refused",
      queue: [{ id: "wrong-q", session_id: "submitted", prompt: "wrong queue", by: "owner", created_at: "now", delivery_state: "refused" }], is_busy: true }); });
    expect(screen.queryByText("submitted target refused")).toBeNull();
    expect(screen.queryByText("wrong queue")).toBeNull();
    expect(screen.getByText("Idle")).toBeInTheDocument();
    expect(input()).toHaveValue("other draft");
    view.rerender(pane("submitted"));
    expect(screen.getByRole("alert")).toHaveTextContent("submitted target refused");
  });
  it("keeps unconfirmed queue evidence visible and blocks another send", () => {
    const handler = vi.fn();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => Promise.resolve())} inFlightUnconfirmed queue={[{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now", delivery_state: "unconfirmed", delivery_error: "partial write" }]} onSendQueuedNow={handler} />);
    expect(screen.getByTestId("queued-diagnostics-q1")).toHaveTextContent(
      "Delivery unconfirmed. Check the session before removing this item.",
    );
    expect(screen.queryByText("partial write")).not.toBeInTheDocument();
    expect(screen.getByTestId("queued-send-now-q1")).toBeDisabled();
    expect(screen.queryByText(/Send Now sends that item/)).toBeNull();
  });
  it("requires confirmation before removing unconfirmed delivery evidence", async () => {
    const onCancelQueued = vi.fn();
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => Promise.resolve())} queue={[{ id: "q1", session_id: "a", prompt: "next", by: "owner", created_at: "now", delivery_state: "unconfirmed" }]} onCancelQueued={onCancelQueued} />);
    fireEvent.click(screen.getByTestId("queued-cancel-q1"));
    expect(confirm).toHaveBeenCalledOnce();
    expect(onCancelQueued).not.toHaveBeenCalled();
    confirm.mockReturnValue(true);
    fireEvent.click(screen.getByTestId("queued-cancel-q1"));
    await waitFor(() => expect(onCancelQueued).toHaveBeenCalledWith("q1"));
    confirm.mockRestore();
  });
  it("does not suggest Send Now when no queued action exists", () => {
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => Promise.resolve())} inFlightUnconfirmed queue={[]} />);
    expect(screen.getByText(/Previous send could not be confirmed/)).toBeInTheDocument();
    expect(screen.queryByText(/Send Now sends that item/)).toBeNull();
  });
  it("clears immediately and displays the sending turn, then reconciles a real-time transcript without duplication", async () => {
    const pending = deferred<unknown>();
    const onSendPrompt = vi.fn(() => pending.promise);
    const { rerender } = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(onSendPrompt)} />);
    fireEvent.change(input(), { target: { value: "hello world" } });
    send();
    expect(input().value).toBe("");
    expect(within(screen.getByTestId("optimistic-user-turn")).getByText("hello world")).toBeInTheDocument();
    expect(within(screen.getByTestId("optimistic-user-turn")).getByText("Sending...")).toBeInTheDocument();
    rerender(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(onSendPrompt)} turns={[turn("hello world")]} />);
    expect(screen.queryByTestId("turn-card-0")).toBeNull();
    await act(async () => { pending.resolve({ status: "sent", delivered: true }); await pending.promise; });
    expect(within(screen.getByTestId("turn-card-0")).getByText("hello world")).toBeInTheDocument();
    expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
  });
  it("restores text and attachments when sending rejects and composer is still empty", async () => {
    const pending = deferred<unknown>();
    sessionDraftMemory.set("a", { promptText: " original ", attachments: [{ name: "note.txt", media_type: "text/plain", data_base64: "eA==" }] });
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    expect(screen.getByText("note.txt")).toBeInTheDocument();
    send();
    expect(input().value).toBe("");
    expect(screen.queryByTestId("attachment-chip-list")).toBeNull();
    await act(async () => { pending.reject(new Error("offline")); await pending.promise.catch(() => {}); });
    expect(input().value).toBe(" original ");
    expect(screen.getByText("note.txt")).toBeInTheDocument();
    expect(screen.getByText("offline")).toBeInTheDocument();
    expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
  });
  it("does not overwrite a new draft on failed or successful sends", async () => {
    const pending = deferred<unknown>();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    fireEvent.change(input(), { target: { value: "first" } }); send();
    fireEvent.change(input(), { target: { value: "new draft" } });
    await act(async () => { pending.reject(new Error("not sent")); await pending.promise.catch(() => {}); });
    expect(input().value).toBe("new draft");
    expect(sessionDraftMemory.get("a")?.promptText).toBe("new draft");
  });
  it("preserves newly attached files instead of restoring an old draft", async () => {
    const pending = deferred<unknown>();
    sessionDraftMemory.set("a", { promptText: "old", attachments: [{ name: "old.txt", media_type: "text/plain", data_base64: "eA==" }] });
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    send();
    fireEvent.change(screen.getByTestId("prompt-file-input"), { target: { files: [new File(["new"], "new.txt", { type: "text/plain" })] } });
    await screen.findByText("new.txt");
    await act(async () => { pending.reject(new Error("failed")); await pending.promise.catch(() => {}); });
    expect(screen.getByText("new.txt")).toBeInTheDocument();
    expect(screen.queryByText("old.txt")).toBeNull();
    expect(input().value).toBe("");
  });
  it("keeps a new draft when a send succeeds", async () => {
    const pending = deferred<unknown>();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    fireEvent.change(input(), { target: { value: "first" } }); send();
    fireEvent.change(input(), { target: { value: "next" } });
    await act(async () => { pending.resolve({ status: "sent", delivered: true }); await pending.promise; });
    expect(input().value).toBe("next");
    expect(sessionDraftMemory.get("a")?.promptText).toBe("next");
  });
  it("keeps a newer target draft on an old failure after unmount", async () => {
    const pending = deferred<unknown>();
    const first = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    fireEvent.change(input(), { target: { value: "old" } }); send();
    first.unmount();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(vi.fn(async () => {}))} />);
    fireEvent.change(input(), { target: { value: "new" } });
    await act(async () => { pending.reject(new Error("old send failed")); await pending.promise.catch(() => {}); });
    expect(input().value).toBe("new");
    expect(sessionDraftMemory.get("a")?.promptText).toBe("new");
  });
  it("restores a failed send to an already remounted empty composer", async () => {
    const pending = deferred<unknown>();
    sessionDraftMemory.set("a", { promptText: "old", attachments: [{ name: "old.txt", media_type: "text/plain", data_base64: "eA==" }] });
    const first = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    send(); first.unmount();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(vi.fn(async () => {}))} />);
    await act(async () => { pending.reject(new Error("old send failed")); await pending.promise.catch(() => {}); });
    expect(input().value).toBe("old");
    expect(screen.getByText("old.txt")).toBeInTheDocument();
    expect(screen.getByText("old send failed")).toBeInTheDocument();
  });
  it("does not restore an old draft while a newer selected file is still loading", async () => {
    const pending = deferred<unknown>();
    const readers: FileReader[] = [];
    const OriginalReader = globalThis.FileReader;
    class DelayedReader {
      onload: ((this: FileReader, ev: ProgressEvent<FileReader>) => unknown) | null = null;
      onerror: ((this: FileReader, ev: ProgressEvent<FileReader>) => unknown) | null = null;
      result: string | null = null;
      readAsDataURL() { readers.push(this as unknown as FileReader); }
    }
    vi.stubGlobal("FileReader", DelayedReader);
    try {
      sessionDraftMemory.set("a", { promptText: "old", attachments: [{ name: "old.txt", media_type: "text/plain", data_base64: "eA==" }] });
      render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
      send();
      fireEvent.change(screen.getByTestId("prompt-file-input"), { target: { files: [new File(["new"], "new.txt", { type: "text/plain" })] } });
      await act(async () => { pending.reject(new Error("failed")); await pending.promise.catch(() => {}); });
      expect(input().value).toBe("");
      expect(screen.queryByText("old.txt")).toBeNull();
      await act(async () => {
        const reader = readers[0];
        Object.defineProperty(reader, "result", { value: "data:text/plain;base64,bmV3" });
        reader.onload?.call(reader, new ProgressEvent("load") as ProgressEvent<FileReader>);
      });
      expect(screen.getByText("new.txt")).toBeInTheDocument();
      expect(screen.queryByText("old.txt")).toBeNull();
    } finally { vi.stubGlobal("FileReader", OriginalReader); }
  });
  it("keeps a delayed attachment with its original session when the target changes", async () => {
    const readers: FileReader[] = [];
    const OriginalReader = globalThis.FileReader;
    class DelayedReader {
      onload: ((this: FileReader, ev: ProgressEvent<FileReader>) => unknown) | null = null;
      onerror: ((this: FileReader, ev: ProgressEvent<FileReader>) => unknown) | null = null;
      result: string | null = null;
      readAsDataURL() { readers.push(this as unknown as FileReader); }
    }
    vi.stubGlobal("FileReader", DelayedReader);
    try {
      const handler = vi.fn(async () => {});
      const { rerender } = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
      fireEvent.change(screen.getByTestId("prompt-file-input"), { target: { files: [new File(["x"], "alpha.txt", { type: "text/plain" })] } });
      rerender(<ChatPane authority={{ tier: "owner", login: "owner" }} agentName="beta" sessionId="b" turns={[]} onSendPrompt={handler} />);
      await act(async () => {
        const reader = readers[0];
        Object.defineProperty(reader, "result", { value: "data:text/plain;base64,eA==" });
        reader.onload?.call(reader, new ProgressEvent("load") as ProgressEvent<FileReader>);
      });
      expect(screen.queryByText("alpha.txt")).toBeNull();
      rerender(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
      expect(screen.getByText("alpha.txt")).toBeInTheDocument();
    } finally { vi.stubGlobal("FileReader", OriginalReader); }
  });
  it("does not hide an identical earlier transcript turn while sending", async () => {
    const pending = deferred<unknown>();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} turns={[turn("same")]} />);
    fireEvent.change(input(), { target: { value: "same" } }); send();
    expect(screen.getByTestId("turn-card-0")).toBeInTheDocument();
    expect(screen.getByTestId("optimistic-user-turn")).toBeInTheDocument();
    await act(async () => { pending.resolve({ queued: true }); await pending.promise; });
  });
  it("restores an inactive target draft after failure without leaking it to the current target", async () => {
    const pending = deferred<unknown>();
    const handler = vi.fn(() => pending.promise);
    const { rerender } = render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
    fireEvent.change(input(), { target: { value: "alpha draft" } }); send();
    rerender(<ChatPane authority={{ tier: "owner", login: "owner" }} agentName="beta" sessionId="b" turns={[]} onSendPrompt={handler} />);
    fireEvent.change(input(), { target: { value: "beta draft" } });
    await act(async () => { pending.reject(new Error("alpha failed")); await pending.promise.catch(() => {}); });
    expect(input().value).toBe("beta draft");
    expect(screen.queryByText("alpha failed")).toBeNull();
    rerender(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} />);
    expect(input().value).toBe("alpha draft");
    expect(screen.getByText("alpha failed")).toBeInTheDocument();
  });
  it("treats an explicit delivery failure as a failure and restores the draft", async () => {
    const pending = deferred<unknown>();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    fireEvent.change(input(), { target: { value: "hello" } }); send();
    await act(async () => { pending.resolve({ status: "sent", delivered: false, delivery_error: "route unavailable" }); await pending.promise; });
    await waitFor(() => expect(input().value).toBe("hello"));
    expect(screen.getByText(/route unavailable/)).toBeInTheDocument();
    expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
  });
  it.each(["principal change", "token change"] as const)(
    "ignores a direct hold after a standalone %s on the same target", async (transition) => {
      const pending = deferred<PromptResponse>();
      const apiClient = new HubApiClient({ fetchImpl: async () => new Response("{}") });
      apiClient.setToken("original-token");
      vi.spyOn(apiClient, "sendSessionPrompt").mockReturnValue(pending.promise);
      const pane = (login: string) => (
        <ChatPane agentName="alpha" sessionId="a" adapter="claude" turns={[]}
          authority={{ tier: "owner", login }} apiClient={apiClient} />
      );
      const { rerender } = render(pane("original-owner"));
      fireEvent.change(input(), { target: { value: "original principal's draft" } });
      fireEvent.change(screen.getByTestId("prompt-file-input"), {
        target: { files: [new File(["private"], "private.txt", { type: "text/plain" })] },
      });
      await screen.findByText("private.txt");
      send();
      expect(screen.getByTestId("optimistic-user-turn")).toBeInTheDocument();

      if (transition === "principal change") rerender(pane("new-owner"));
      else apiClient.setToken("new-token");
      await act(async () => { pending.resolve(directHold); await pending.promise; });

      expect(input()).toHaveValue("");
      expect(screen.queryByText("private.txt")).toBeNull();
      expect(screen.queryByText(/Nothing was sent or queued/)).toBeNull();
      expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
      expect(sessionDraftMemory.has("a")).toBe(false);
      expect(window.localStorage.getItem(DRAFT_STORAGE_PREFIX + "a")).toBeNull();
      expect(sessionSendErrors.has("a")).toBe(false);
    },
  );
  it.each(["target switch", "remount"] as const)(
    "restores the submitted draft after a direct hold during a same-auth %s", async (navigation) => {
      const pending = deferred<PromptResponse>();
      const handler = () => pending.promise;
      const pane = (sessionId: string) => <ChatPane authority={{ tier: "owner", login: "owner" }} {...props(handler)} sessionId={sessionId} adapter="claude" />;
      const first = render(pane("a"));
      fireEvent.change(input(), { target: { value: " draft text " } });
      fireEvent.change(screen.getByTestId("prompt-file-input"), {
        target: { files: [new File(["draft"], "draft.txt", { type: "text/plain" })] },
      });
      await screen.findByText("draft.txt");
      send();

      if (navigation === "target switch") {
        first.rerender(pane("b"));
        fireEvent.change(input(), { target: { value: "other draft" } });
      } else {
        first.unmount();
        render(pane("a"));
      }
      await act(async () => { pending.resolve(directHold); await pending.promise; });

      if (navigation === "target switch") {
        expect(input()).toHaveValue("other draft");
        expect(screen.queryByText(/Nothing was sent or queued/)).toBeNull();
        first.rerender(pane("a"));
      }
      expect(input()).toHaveValue(" draft text ");
      expect(screen.getByText("draft.txt")).toBeInTheDocument();
      expect(screen.getByText(/Nothing was sent or queued/)).toBeInTheDocument();
      expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
    },
  );
  it("removes the in-flight turn when the request is queued", async () => {
    const pending = deferred<unknown>();
    render(<ChatPane authority={{ tier: "owner", login: "owner" }} {...props(() => pending.promise)} />);
    fireEvent.change(input(), { target: { value: "queued message" } }); send();
    expect(screen.getByTestId("optimistic-user-turn")).toBeInTheDocument();
    await act(async () => { pending.resolve({ status: "queued", queued: true }); await pending.promise; });
    expect(screen.queryByTestId("optimistic-user-turn")).toBeNull();
    expect(input().value).toBe("");
  });
});
