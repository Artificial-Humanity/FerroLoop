import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import { HubApiClient } from "../api/client";
import type { HubWsClient } from "../api/ws";
import { ChatPane } from "../components/ChatPane";
import type { HubAuthority } from "../types/api";

// jsdom exposes the element without the native open/close methods.
const dialogPrototype = HTMLDialogElement.prototype;
const originalShowModal = Object.getOwnPropertyDescriptor(dialogPrototype, "showModal");
const originalClose = Object.getOwnPropertyDescriptor(dialogPrototype, "close");
beforeAll(() => {
  Object.defineProperties(dialogPrototype, {
    showModal: { configurable: true, value(this: HTMLDialogElement) { this.open = true; } },
    close: { configurable: true, value(this: HTMLDialogElement) {
      this.open = false;
      this.dispatchEvent(new Event("close"));
    } },
  });
});
afterAll(() => {
  for (const [method, descriptor] of [["showModal", originalShowModal], ["close", originalClose]] as const) {
    if (descriptor) Object.defineProperty(dialogPrototype, method, descriptor);
    else Reflect.deleteProperty(dialogPrototype, method);
  }
});

const owner: HubAuthority = { tier: "owner", login: "operator" };
const refusedPrompt = "<b>Refused original prompt</b>";
const recoveryItems = [
  { id: "queue:v2/?#", session_id: "original-session", kind: "queued", delivery_state: "refused", prompt: refusedPrompt },
  { id: "queue:pending", session_id: "original-session", kind: "queued", delivery_state: "pending", prompt: "Pending original draft" },
  { id: "queue:uncertain", session_id: "original-session", kind: "queued", delivery_state: "unconfirmed", prompt: "Uncertain original prompt" },
  { id: "marker:direct", session_id: "original-session", kind: "direct", delivery_state: "unconfirmed" },
];

function json(value: unknown, status = 200) {
  return new Response(JSON.stringify(value), { status, headers: { "Content-Type": "application/json" } });
}

function makeHub({ authority = owner, successor = false, recovery = () => json({ items: recoveryItems }),
  dismiss = () => new Response(null, { status: 204 }) }: {
  authority?: HubAuthority;
  successor?: boolean;
  recovery?: () => Response | Promise<Response>;
  dismiss?: () => Response | Promise<Response>;
} = {}) {
  const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const path = String(input);
    if (path === "/api/v1/auth/session") return json({ authenticated: true, authority });
    if (path === "/api/v1/sessions") return json({ sessions: successor
      ? [{ id: "live-successor", persona: "ferris", adapter: "claude", status: "active", source: "route" }]
      : [] });
    if (path.endsWith("/transcript")) return json({ session_id: "live-successor", queue: [], turns: successor
      ? [{ index: 0, role: "assistant", content: "Live successor transcript", tool_calls: [] }]
      : [] });
    if (path === "/api/v1/prompt-recovery" && (init?.method ?? "GET") === "GET") return recovery();
    if (path.startsWith("/api/v1/prompt-recovery/") && init?.method === "DELETE") return dismiss();
    return json({});
  });
  const api = new HubApiClient({ fetchImpl });
  const socket = { setToken() {}, connect() {}, disconnect() {}, onStatusChange: () => () => {},
    subscribe: () => () => {},
  } as unknown as HubWsClient;
  const requests = () => fetchImpl.mock.calls.map(([input, init]) => [init?.method ?? "GET", String(input)]);
  return { api, socket, requests };
}

async function openRecovery() {
  fireEvent.click(await screen.findByRole("button", { name: "Prompt recovery" }));
  return within(screen.getByRole("dialog", { name: "Prompt recovery" }));
}

async function selectForDismissal(panel: ReturnType<typeof within>, prompt = refusedPrompt) {
  await panel.findByText(prompt);
  const item = panel.getAllByRole("listitem").find((row: HTMLElement) => within(row).queryByText(prompt));
  expect(item).toBeDefined();
  fireEvent.click(within(item!).getByRole("button", { name: "Dismiss" }));
  return within(screen.getByRole("dialog", { name: "Dismiss recovery item?" }));
}

describe("standalone prompt recovery", () => {
  it("lets an owner review and dismiss an exact old record while a successor is selected", async () => {
    const { api, socket, requests } = makeHub({ successor: true });
    await act(async () => { render(<App apiClient={api} wsClient={socket} />); });
    expect(await screen.findByText("Live successor transcript")).toBeInTheDocument();
    const startupRequestCount = requests().length;
    expect(requests().every(([, path]) => !path.includes("prompt-recovery"))).toBe(true);
    const panel = await openRecovery();
    const confirmation = await selectForDismissal(panel);
    expect(confirmation.getByText(refusedPrompt)).toBeInTheDocument();
    expect(confirmation.getByText(refusedPrompt).querySelector("b")).toBeNull();
    expect(confirmation.getByText(/removes only this recovery record/i)).toBeInTheDocument();
    expect(confirmation.getByRole("button", { name: "Cancel" })).toHaveFocus();

    fireEvent.click(confirmation.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog", { name: "Dismiss recovery item?" })).toBeNull();
    expect(requests().slice(startupRequestCount)).toEqual([["GET", "/api/v1/prompt-recovery"]]);

    const confirmAgain = await selectForDismissal(panel);
    fireEvent.click(confirmAgain.getByRole("button", { name: "Dismiss item" }));
    expect(await panel.findByText("Recovery item dismissed.")).toHaveAttribute("role", "status");
    expect(panel.queryByText(refusedPrompt)).toBeNull();
    expect(panel.getByText("Pending original draft")).toBeInTheDocument();
    expect(panel.getAllByRole("listitem")).toHaveLength(3);
    expect(requests().slice(startupRequestCount)).toEqual([
      ["GET", "/api/v1/prompt-recovery"],
      ["DELETE", "/api/v1/prompt-recovery/queue%3Av2%2F%3F%23"],
    ]);
  });

  it("lists queued and direct recovery records with no selected agent or live session", async () => {
    const { api, socket } = makeHub();
    await act(async () => { render(<App apiClient={api} wsClient={socket} initialSelectedAgentName="" />); });
    const panel = await openRecovery();
    expect(await panel.findByText("Pending draft")).toBeInTheDocument();
    expect(panel.getByText("Delivery refused")).toBeInTheDocument();
    expect(panel.getAllByText("Delivery unconfirmed")).toHaveLength(2);
    const directRow = panel.getAllByRole("listitem").find((row) => within(row).queryByText("Direct prompt"));
    expect(directRow).toBeDefined();
    expect(within(directRow!).getByText("original-session")).toBeInTheDocument();
    expect(panel.getByText(/may already have reached the agent/i)).toBeInTheDocument();
  });

  it("does not expose the recovery control or request recovery for a shared peer", async () => {
    const { api, socket, requests } = makeHub({ authority: { tier: "peer", agent: owner.login }, successor: true });
    await act(async () => { render(<App apiClient={api} wsClient={socket} />); });
    expect(await screen.findByText("Live successor transcript")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Prompt recovery" })).toBeNull();
    expect(requests().every(([, path]) => !path.includes("prompt-recovery"))).toBe(true);
  });

  it.each([
    [404, /changed or is no longer available/i],
    [409, /being processed/i],
    [403, /owner access/i],
    [503, /could not confirm dismissal/i],
  ] as const)("offers a manual refresh when dismissal returns HTTP %i", async (status, message) => {
    let items = recoveryItems;
    const { api, socket, requests } = makeHub({ recovery: () => json({ items }), dismiss: () => json({}, status) });
    await act(async () => { render(<App apiClient={api} wsClient={socket} initialSelectedAgentName="" />); });
    const panel = await openRecovery();
    const confirmation = await selectForDismissal(panel);
    fireEvent.click(confirmation.getByRole("button", { name: "Dismiss item" }));
    expect(await panel.findByRole("alert")).toHaveTextContent(message);
    expect(panel.queryByText("Recovery item dismissed.")).toBeNull();
    if (status === 403) {
      expect(panel.queryByText(refusedPrompt)).toBeNull();
    } else {
      expect(panel.getByText(refusedPrompt)).toBeInTheDocument();
      for (const button of panel.getAllByRole("button", { name: "Dismiss" })) expect(button).toBeDisabled();
    }
    expect(requests().filter(([, path]) => path.includes("prompt-recovery"))).toHaveLength(2);

    items = [];
    fireEvent.click(panel.getByRole("button", { name: "Refresh recovery" }));
    expect(await panel.findByText("No prompts to review.")).toBeInTheDocument();
    expect(requests().filter(([, path]) => path.includes("prompt-recovery"))).toHaveLength(3);
  });

  it.each([401, 403])("clears a previously visible list when manual refresh returns HTTP %i", async (status) => {
    let response = json({ items: recoveryItems });
    const { api } = makeHub({ recovery: () => response });
    render(<ChatPane apiClient={api} authority={owner} getSessionSettingsAuthEpoch={() => 0} turns={[]} />);
    const panel = await openRecovery();
    expect(await panel.findByText(refusedPrompt)).toBeInTheDocument();
    response = json({}, status);
    fireEvent.click(panel.getByRole("button", { name: "Refresh recovery" }));
    expect(await panel.findByRole("alert")).toHaveTextContent(/owner access/i);
    expect(panel.queryByRole("list", { name: "Recovery items" })).toBeNull();
  });

  it("allows closing while dismissal is pending and sends no second DELETE", async () => {
    let release!: (response: Response) => void;
    const delayed = new Promise<Response>((resolve) => { release = resolve; });
    const { api, requests } = makeHub({ dismiss: () => delayed });
    render(<ChatPane apiClient={api} authority={owner} getSessionSettingsAuthEpoch={() => 0} turns={[]} />);
    const panel = await openRecovery();
    const confirmation = await selectForDismissal(panel);
    fireEvent.click(confirmation.getByRole("button", { name: "Dismiss item" }));
    expect(panel.getByRole("status")).toHaveTextContent("Waiting for the Hub to confirm dismissal.");
    expect(screen.queryByRole("dialog", { name: "Dismiss recovery item?" })).toBeNull();
    fireEvent.click(panel.getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog", { name: "Prompt recovery" })).toBeNull();
    const reopened = await openRecovery();
    expect(reopened.getByRole("button", { name: "Refresh recovery" })).toHaveAttribute("aria-disabled", "true");
    expect(requests().filter(([, path]) => path.includes("prompt-recovery"))).toEqual([
      ["GET", "/api/v1/prompt-recovery"], ["DELETE", "/api/v1/prompt-recovery/queue%3Av2%2F%3F%23"],
    ]);
    await act(async () => { release(new Response(null, { status: 204 })); await delayed; });
    expect(reopened.getByRole("status")).toHaveTextContent("Recovery item dismissed.");
    expect(reopened.getByRole("button", { name: "Refresh recovery" })).toHaveAttribute("aria-disabled", "false");
  });

  it("discards the open panel and ignores a late owner response across a credential change", async () => {
    let release!: (response: Response) => void;
    const delayed = new Promise<Response>((resolve) => { release = resolve; });
    let recovery = () => delayed;
    let authEpoch = 0;
    const getAuthEpoch = () => authEpoch;
    const { api } = makeHub({ recovery: () => recovery() });
    const { rerender } = render(<ChatPane apiClient={api} authority={owner} getSessionSettingsAuthEpoch={getAuthEpoch} turns={[]} />);
    await openRecovery();
    authEpoch += 1;
    rerender(<ChatPane apiClient={api} authority={owner} getSessionSettingsAuthEpoch={getAuthEpoch} turns={[]} />);
    await act(async () => { release(json({ items: recoveryItems })); await delayed; });
    expect(screen.queryByRole("dialog", { name: "Prompt recovery" })).toBeNull();
    recovery = async () => json({ items: [] });
    const panel = await openRecovery();
    expect(await panel.findByText("No prompts to review.")).toBeInTheDocument();
    expect(panel.queryByText(refusedPrompt)).toBeNull();
  });
});
