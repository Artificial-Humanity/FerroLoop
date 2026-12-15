import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { TerminalPane, formatTerminalOutputLog } from "../components/TerminalPane";
import type { HubWsFrame } from "../types/api";

describe("TerminalPane", () => {
  it("renders non-Owner authority refusal banner and triggers onOpenPairing when not Owner", () => {
    const onOpenPairing = vi.fn();
    const onSendTerminalFrame = vi.fn();

    render(
      <TerminalPane
        authority={{ tier: "peer", agent: "wesley" }}
        sessionId="term-sess-01"
        cwd="/home/lmcfarlin/worktrees/fl-ferrodeck-ui"
        onOpenPairing={onOpenPairing}
        onSendTerminalFrame={onSendTerminalFrame}
      />,
    );

    expect(
      screen.getByText(/Owner authority required for interactive terminal sessions/i),
    ).toBeInTheDocument();
    expect(onSendTerminalFrame).not.toHaveBeenCalled();

    const pairBtn = screen.getByRole("button", { name: /Authenticate as Owner|Open Pairing/i });
    fireEvent.click(pairBtn);
    expect(onOpenPairing).toHaveBeenCalledTimes(1);
  });

  it("manages Owner terminal open, output streaming, input dispatch, and close lifecycle", async () => {
    const onSendTerminalFrame = vi.fn();
    let subscribedHandler: ((frame: HubWsFrame) => void) | null = null;

    const mockWsClient = {
      subscribe: vi.fn((channel: string, cb: (frame: HubWsFrame) => void) => {
        if (channel === "terminal") {
          subscribedHandler = cb;
        }
        return () => {
          subscribedHandler = null;
        };
      }),
      sendFrame: vi.fn((channel: string, event: string, data: unknown) => {
        onSendTerminalFrame(event, data);
        return true;
      }),
    };

    const { unmount } = render(
      <TerminalPane
        authority={{ tier: "owner", login: "lmcfarlin" }}
        sessionId="term-owner-01"
        cwd="/home/lmcfarlin/Projects/Artificial-Humanity/FerroLoop"
        wsClient={mockWsClient as never}
        onSendTerminalFrame={onSendTerminalFrame}
      />,
    );

    // 1. Sends "open" event on mount
    await waitFor(() => {
      expect(onSendTerminalFrame).toHaveBeenCalledWith(
        "open",
        expect.objectContaining({
          session_id: "term-owner-01",
          cwd: "/home/lmcfarlin/Projects/Artificial-Humanity/FerroLoop",
          command: ["/bin/bash", "-i"],
        }),
      );
    });

    // 2. Streams "output" into accessible terminal-output-log
    expect(subscribedHandler).not.toBeNull();
    act(() => {
      subscribedHandler?.({
        channel: "terminal",
        event: "output",
        data: {
          session_id: "term-owner-01",
          stream: "stdout",
          data: "lmcfarlin@ai-lab-0:~/FerroLoop$ fl status\r\nAll systems operational\r\n",
        },
      });
    });

    const outputLog = screen.getByTestId("terminal-output-log");
    expect(outputLog).toHaveTextContent(/All systems operational/i);

    // 3. Dispatches command input via quick-command bar
    const cmdInput = screen.getByPlaceholderText(/Enter shell command/i) as HTMLInputElement;
    fireEvent.change(cmdInput, { target: { value: "cargo test --workspace" } });
    fireEvent.click(screen.getByRole("button", { name: /Send Command/i }));

    await waitFor(() => {
      expect(onSendTerminalFrame).toHaveBeenCalledWith(
        "input",
        expect.objectContaining({
          session_id: "term-owner-01",
          data: "cargo test --workspace\n",
        }),
      );
    });

    // 4. Clicking Reconnect / New Shell emits "close" followed by "open"
    onSendTerminalFrame.mockClear();
    fireEvent.click(screen.getByRole("button", { name: /Reconnect \/ New Shell/i }));
    expect(onSendTerminalFrame).toHaveBeenNthCalledWith(
      1,
      "close",
      expect.objectContaining({
        session_id: "term-owner-01",
      }),
    );
    expect(onSendTerminalFrame).toHaveBeenNthCalledWith(
      2,
      "open",
      expect.objectContaining({
        session_id: "term-owner-01",
        cwd: "/home/lmcfarlin/Projects/Artificial-Humanity/FerroLoop",
        command: ["/bin/bash", "-i"],
      }),
    );

    // 5. Sends "close" event on unmount
    onSendTerminalFrame.mockClear();
    unmount();
    expect(onSendTerminalFrame).toHaveBeenCalledWith(
      "close",
      expect.objectContaining({
        session_id: "term-owner-01",
      }),
    );
  });

  it("enforces left alignment on xterm-container and terminal-output-log and strips ANSI/non-PTY startup noise", () => {
    expect(
      formatTerminalOutputLog(
        "bash: cannot set terminal process group (1234): Inappropriate ioctl for device\r\nbash: no job control in this shell\r\n\u001b[32mlmcfarlin@ai-lab-0\u001b[0m:~$ fl status\r\nOK\r\n",
      ),
    ).toBe("lmcfarlin@ai-lab-0:~$ fl status\nOK\n");

    render(
      <TerminalPane
        authority={{ tier: "owner", login: "lmcfarlin" }}
        sessionId="term-align-01"
        cwd="/home/lmcfarlin/Projects/Artificial-Humanity/FerroLoop"
        onSendTerminalFrame={vi.fn()}
      />,
    );

    const xtermContainer = screen.getByTestId("xterm-container");
    const outputLog = screen.getByTestId("terminal-output-log");
    expect(xtermContainer.style.textAlign).toBe("left");
    expect(outputLog.style.textAlign).toBe("left");
    expect(outputLog).toHaveClass("sr-only");
    expect(outputLog.style.position).toBe("absolute");
    const quickForm = screen.getByTestId("terminal-quick-command-form");
    expect(quickForm.style.flexDirection).toBe("row");
  });

  it("reflows full rawOutputLog via term.reset() and term.write() when narrowing and widening terminal columns, and resets rawOutputLog on Clear", () => {
    let subscribedHandler: ((frame: HubWsFrame) => void) | null = null;
    const mockWsClient = {
      subscribe: vi.fn((channel: string, cb: (frame: HubWsFrame) => void) => {
        if (channel === "terminal") {
          subscribedHandler = cb;
        }
        return () => {
          subscribedHandler = null;
        };
      }),
      sendFrame: vi.fn(() => true),
    };

    let nextFitCols = 100;
    const writtenBuffer: string[] = [];
    const mockTerm = {
      cols: 100,
      rows: 28,
      open: vi.fn(),
      loadAddon: vi.fn(),
      onData: vi.fn(() => ({ dispose: vi.fn() })),
      onResize: vi.fn(() => ({ dispose: vi.fn() })),
      write: vi.fn((data: string) => {
        writtenBuffer.push(data);
      }),
      reset: vi.fn(() => {
        writtenBuffer.length = 0;
      }),
      clear: vi.fn(),
      dispose: vi.fn(),
    };
    const mockFitAddon = {
      fit: vi.fn(() => {
        mockTerm.cols = nextFitCols;
      }),
    };

    const { unmount } = render(
      <TerminalPane
        authority={{ tier: "owner", login: "lmcfarlin" }}
        sessionId="term-reflow-01"
        cwd="/home/lmcfarlin/Projects/Artificial-Humanity/FerroLoop"
        wsClient={mockWsClient as never}
        createTerminal={() => mockTerm}
        createFitAddon={() => mockFitAddon}
      />,
    );

    const promptChunk =
      "\u001b[01;32mlmcfarlin@ai-lab-0\u001b[00m:\u001b[01;34m~/Projects/Artificial-Humanity/FerroLoop\u001b[00m$ ";
    act(() => {
      subscribedHandler?.({
        channel: "terminal",
        event: "output",
        data: {
          session_id: "term-reflow-01",
          stream: "stdout",
          data: promptChunk,
        },
      });
    });

    expect(mockTerm.write).toHaveBeenCalledTimes(1);
    expect(writtenBuffer.join("")).toContain("Artificial-Humanity/FerroLoop");

    // 1. Narrow terminal from 100 cols to 38 cols -> resets and re-writes full promptChunk
    nextFitCols = 38;
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(mockTerm.reset).toHaveBeenCalledTimes(1);
    expect(mockTerm.write).toHaveBeenCalledTimes(2);
    expect(mockTerm.write).toHaveBeenLastCalledWith(promptChunk);
    expect(writtenBuffer.join("")).toBe(promptChunk);

    // 2. Widen terminal back from 38 cols to 100 cols -> resets and re-writes full promptChunk without losing middle characters
    nextFitCols = 100;
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(mockTerm.reset).toHaveBeenCalledTimes(2);
    expect(mockTerm.write).toHaveBeenCalledTimes(3);
    expect(mockTerm.write).toHaveBeenLastCalledWith(promptChunk);
    expect(writtenBuffer.join("")).toBe(promptChunk);

    // 3. Clicking Clear resets rawOutputLogRef so subsequent column resizes do not replay cleared output
    fireEvent.click(screen.getByRole("button", { name: /^Clear$/i }));
    expect(mockTerm.reset).toHaveBeenCalledTimes(3);
    expect(mockTerm.clear).toHaveBeenCalledTimes(1);
    expect(writtenBuffer.join("")).toBe("");

    nextFitCols = 60;
    act(() => {
      window.dispatchEvent(new Event("resize"));
    });
    expect(mockTerm.write).toHaveBeenCalledTimes(3);
    expect(writtenBuffer.join("")).toBe("");

    unmount();
  });
});

function renderQuickCommand() {
  let receive: ((frame: HubWsFrame) => void) | undefined;
  let reportStatus: ((connected: boolean) => void) | undefined;
  const wsClient = {
    subscribe: vi.fn((_: string, handler: (frame: HubWsFrame) => void) => {
      receive = handler;
      return () => { receive = undefined; };
    }),
    onStatusChange: vi.fn((handler: (connected: boolean) => void) => {
      reportStatus = handler;
      return () => { reportStatus = undefined; };
    }),
    sendFrame: vi.fn((_channel: string, _event: string, _payload: unknown, _options?: unknown) => true),
  };
  const authority = { tier: "owner" as const, login: "operator" };
  const pane = render(<TerminalPane authority={authority} sessionId="shell-a" wsClient={wsClient as never} />);
  const input = screen.getByRole("textbox", { name: "Shell Command" });
  const button = screen.getByRole("button", { name: "Send Command" });
  const submit = (text: string) => {
    fireEvent.change(input, { target: { value: text } });
    fireEvent.click(button);
    const request = [...wsClient.sendFrame.mock.calls].reverse().find(([, event]) => event === "input")?.[2];
    return request as { session_id: string; request_id: string };
  };
  return {
    wsClient,
    pane,
    authority,
    input,
    button,
    submit,
    frame: (event: string, data: unknown) => act(() => receive?.({ channel: "terminal", event, data })),
    status: (connected: boolean) => act(() => reportStatus?.(connected)),
  };
}

describe("Quick Command receipts", () => {
  it("keeps the draft when the browser refuses input and never queues it for reconnect", () => {
    const { wsClient, input, submit } = renderQuickCommand();
    wsClient.sendFrame.mockReturnValue(false);
    submit("fl status");
    expect(input).toHaveValue("fl status");
    expect(screen.getByRole("status")).toHaveTextContent(/not sent/i);
    expect(wsClient.sendFrame).toHaveBeenLastCalledWith("terminal", "input", {
      session_id: "shell-a", request_id: expect.any(String), data: "fl status\n",
    }, { queueWhenDisconnected: false });
  });

  it("keeps a draft on a matching Hub backlog refusal and ignores other receipts", () => {
    const { frame, input, button, submit } = renderQuickCommand();
    const request = submit("fl status");
    expect(input).toHaveValue("fl status");
    expect(button).toBeDisabled();
    frame("input_accepted", { ...request, session_id: "shell-other" });
    frame("input_accepted", { ...request, request_id: "request-other" });
    expect(input).toHaveValue("fl status");
    expect(button).toBeDisabled();

    frame("error", {
      session_id: request.session_id, request_id: request.request_id,
      status: 503, code: "input_backlog_full", message: "Terminal input backlog is full",
    });
    expect(input).toHaveValue("fl status");
    expect(button).toBeEnabled();
    expect(screen.getByRole("status")).toHaveTextContent("Terminal input backlog is full");

    const retry = submit("fl status");
    expect(retry.request_id).not.toBe(request.request_id);
    frame("input_accepted", retry);
    expect(input).toHaveValue("");
    expect(screen.getByRole("status")).toHaveTextContent(/queued for terminal input/i);
  });

  it("keeps a draft that the operator edited while waiting for an acceptance", () => {
    const { frame, input, submit } = renderQuickCommand();
    const request = submit("fl status");
    fireEvent.change(input, { target: { value: "git status" } });
    fireEvent.change(input, { target: { value: "fl status" } });
    frame("input_accepted", request);
    expect(input).toHaveValue("fl status");
    expect(screen.getByRole("status")).toHaveTextContent(/queued for terminal input/i);
  });

  it("marks an outstanding request uncertain on disconnect without retrying it", () => {
    const { frame, input, status, submit, wsClient } = renderQuickCommand();
    const request = submit("fl status");
    status(false);
    status(true);
    frame("input_accepted", request);
    expect(input).toHaveValue("fl status");
    expect(screen.getByRole("status")).toHaveTextContent(/unknown/i);
    expect(wsClient.sendFrame.mock.calls.filter(([, event]) => event === "input")).toHaveLength(1);
  });

  it("preserves a draft when a receipt is missing for the wait interval", () => {
    vi.useFakeTimers();
    try {
      const { frame, input, button, submit } = renderQuickCommand();
      const request = submit("fl status");
      expect(button).toBeDisabled();
      act(() => vi.advanceTimersByTime(15_000));
      frame("input_accepted", request);
      expect(button).toBeEnabled();
      expect(input).toHaveValue("fl status");
      expect(screen.getByRole("status")).toHaveTextContent(/unknown/i);
    } finally {
      vi.useRealTimers();
    }
  });

  it("ignores an old acceptance after switching away and back to a shell", () => {
    const { authority, frame, input, pane, submit, wsClient } = renderQuickCommand();
    const oldRequest = submit("fl status");
    pane.rerender(<TerminalPane authority={authority} sessionId="shell-b" wsClient={wsClient as never} />);
    pane.rerender(<TerminalPane authority={authority} sessionId="shell-a" wsClient={wsClient as never} />);
    frame("input_accepted", oldRequest);
    expect(input).toHaveValue("fl status");
    expect(screen.getByRole("status")).toHaveTextContent(/unknown/i);
  });

  it("ignores a late acceptance after replacing a shell with the same ID", () => {
    const { frame, input, submit } = renderQuickCommand();
    const oldRequest = submit("fl status");
    fireEvent.click(screen.getByRole("button", { name: /Reconnect \/ New Shell/i }));
    frame("input_accepted", oldRequest);
    expect(input).toHaveValue("fl status");
    expect(screen.getByRole("status")).toHaveTextContent(/unknown/i);
    const newRequest = submit("git status");
    frame("input_accepted", oldRequest);
    expect(input).toHaveValue("git status");
    frame("input_accepted", newRequest);
    expect(input).toHaveValue("");
  });
});
