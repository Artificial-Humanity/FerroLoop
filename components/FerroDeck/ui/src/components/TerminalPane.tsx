import React, { useCallback, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import type { HubWsClient } from "../api/ws";
import type {
  HubAuthority,
  HubWsFrame,
  TerminalClosePayload,
  TerminalExitedPayload,
  TerminalInputPayload,
  TerminalInputReceiptPayload,
  TerminalInputErrorPayload,
  TerminalOpenedPayload,
  TerminalOpenPayload,
  TerminalOutputPayload,
  TerminalResizePayload,
} from "../types/api";

export interface TerminalLike {
  cols: number;
  rows: number;
  open: (parent: HTMLElement) => void;
  loadAddon: (addon: FitAddon) => void;
  onData: (listener: (data: string) => void) => { dispose: () => void };
  onResize: (
    listener: (size: { cols: number; rows: number }) => void,
  ) => { dispose: () => void };
  write: (data: string) => void;
  reset: () => void;
  clear: () => void;
  dispose: () => void;
}

export interface FitAddonLike {
  fit: () => void;
}

export interface QuickCommandDraft {
  input: string;
  message: string;
}

export interface TerminalPaneProps {
  quickCommandDraft?: QuickCommandDraft;
  authority?: HubAuthority | null;
  sessionId?: string | null;
  cwd?: string | null;
  wsClient?: HubWsClient | null;
  terminalFrames?: HubWsFrame[];
  onSendTerminalFrame?: (event: string, data: unknown) => boolean | void;
  onOpenPairing?: () => void;
  /** Optional factory overrides for testing xterm resize/reflow behavior in headless environments. */
  createTerminal?: () => TerminalLike;
  createFitAddon?: () => FitAddonLike;
}

interface PendingQuickCommand {
  requestId: string;
  sessionId: string;
  draftRevision: number;
  timeout: ReturnType<typeof setTimeout>;
}

const QUICK_COMMAND_RECEIPT_TIMEOUT_MS = 15_000;
const UNKNOWN_QUICK_COMMAND_OUTCOME = "Command outcome unknown. Check terminal output before retrying.";
let nextQuickCommandId = 0;

const ANSI_ESCAPE_REGEX =
  // eslint-disable-next-line no-control-regex
  /\u001b\[[0-?]*[ -/]*[@-~]|\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)|\u001b[@-Z\\-_]/g;

/** Upper bound on the accessible output buffer; older output is dropped. */
export const MAX_TERMINAL_LOG_CHARS = 200_000;

export function appendTerminalLog(prev: string, chunk: string): string {
  const next = prev + chunk;
  return next.length > MAX_TERMINAL_LOG_CHARS
    ? next.slice(next.length - MAX_TERMINAL_LOG_CHARS)
    : next;
}

export function formatTerminalOutputLog(raw: string): string {
  if (!raw) {
    return "";
  }
  const stripped = raw
    .replace(ANSI_ESCAPE_REGEX, "")
    .replace(/\r\n/g, "\n")
    .replace(/\r/g, "\n");
  const lines = stripped.split("\n").filter((line) => {
    const lower = line.toLowerCase();
    if (lower.includes("cannot set terminal process group")) {
      return false;
    }
    if (lower.includes("no job control in this shell")) {
      return false;
    }
    return true;
  });
  return lines.join("\n").trimStart();
}

export const TerminalPane: React.FC<TerminalPaneProps> = ({
  quickCommandDraft,
  authority,
  sessionId,
  cwd,
  wsClient,
  terminalFrames,
  onSendTerminalFrame,
  onOpenPairing,
  createTerminal,
  createFitAddon,
}) => {
  const isOwner = authority?.tier === "owner";
  const effectiveSessionId = sessionId || "default-shell";
  // No hard-coded fallback: a developer's home path is wrong (and disclosing)
  // for every other operator. When unset the hub chooses the shell's cwd.
  const effectiveCwd = cwd || undefined;

  const containerRef = useRef<HTMLDivElement | null>(null);
  const termRef = useRef<TerminalLike | null>(null);
  const fitAddonRef = useRef<FitAddonLike | null>(null);
  const rawOutputLogRef = useRef<string>("");
  const lastColsRef = useRef<number>(100);
  const lastRowsRef = useRef<number>(28);
  const createTerminalRef = useRef(createTerminal);
  createTerminalRef.current = createTerminal;
  const createFitAddonRef = useRef(createFitAddon);
  createFitAddonRef.current = createFitAddon;
  const processedFrameCountRef = useRef<number>(0);
  const prevFirstFrameRef = useRef<HubWsFrame | undefined>(undefined);
  const prevSessionForFramesRef = useRef<string>(effectiveSessionId);

  const [outputLog, setOutputLog] = useState<string>("");
  const [commandInput, setCommandInput] = useState(() => quickCommandDraft?.input ?? "");
  const [commandFeedback, setCommandFeedback] = useState(() => ({
    pending: false,
    message: quickCommandDraft?.message ?? "",
  }));
  const updateCommandInput = useCallback((input: string) => {
    if (quickCommandDraft) quickCommandDraft.input = input;
    setCommandInput(input);
  }, [quickCommandDraft]);
  const commandStatusId = useId();
  const commandDraftRevisionRef = useRef(0);
  const pendingQuickCommandRef = useRef<PendingQuickCommand | null>(null);
  const commandReceiptLostRef = useRef(false);
  const [shellStatus, setShellStatus] = useState<string>("idle");
  const [colsRows, setColsRows] = useState<{ cols: number; rows: number }>({
    cols: 100,
    rows: 28,
  });

  const onSendTerminalFrameRef = useRef(onSendTerminalFrame);
  onSendTerminalFrameRef.current = onSendTerminalFrame;
  const wsClientRef = useRef(wsClient);
  wsClientRef.current = wsClient;

  const emitTerminalEvent = useCallback((event: string, data: unknown) => {
    if (onSendTerminalFrameRef.current) {
      return onSendTerminalFrameRef.current(event, data) !== false;
    }
    // Only `open` may wait for a connection. Input, resize and close are
    // meaningful on the live shell alone.
    const client = wsClientRef.current;
    if (!client) return false;
    return event === "open"
      ? client.sendFrame("terminal", event, data)
      : client.sendFrame("terminal", event, data, { queueWhenDisconnected: false });
  }, []);

  const finishQuickCommand = useCallback((message: string) => {
    const pending = pendingQuickCommandRef.current;
    if (!pending) return;
    clearTimeout(pending.timeout);
    pendingQuickCommandRef.current = null;
    if (quickCommandDraft) quickCommandDraft.message = message;
    setCommandFeedback({ pending: false, message });
  }, [quickCommandDraft]);

  useLayoutEffect(() => {
    if (commandReceiptLostRef.current) {
      commandReceiptLostRef.current = false;
      setCommandFeedback({ pending: false, message: UNKNOWN_QUICK_COMMAND_OUTCOME });
    }
    return () => {
      const pending = pendingQuickCommandRef.current;
      if (pending) {
        clearTimeout(pending.timeout);
        pendingQuickCommandRef.current = null;
        commandReceiptLostRef.current = true;
      }
    };
  }, [isOwner, effectiveSessionId, effectiveCwd, wsClient]);

  const handleIncomingFrame = useCallback(
    (frame: HubWsFrame) => {
      if (frame.channel !== "terminal") {
        return;
      }
      if (!frame.data || typeof frame.data !== "object") {
        return;
      }
      if (frame.event === "input_accepted" || frame.event === "error") {
        const pending = pendingQuickCommandRef.current;
        const receipt = frame.data as TerminalInputReceiptPayload | TerminalInputErrorPayload;
        if (!pending || receipt.request_id !== pending.requestId ||
          receipt.session_id !== pending.sessionId || receipt.session_id !== effectiveSessionId) return;
        if (frame.event === "input_accepted") {
          if (commandDraftRevisionRef.current === pending.draftRevision) updateCommandInput("");
          finishQuickCommand("Command queued for terminal input.");
        } else {
          const error = receipt as TerminalInputErrorPayload;
          const message = typeof error.message === "string" ? error.message.trim() : "";
          finishQuickCommand(message ? `Command refused. ${message}` : "Command refused by the terminal.");
        }
        return;
      }

      if (frame.event === "opened") {
        const payload = frame.data as TerminalOpenedPayload;
        if (!payload.session_id || payload.session_id === effectiveSessionId) {
          setShellStatus(`connected${payload.pid ? ` (pid ${payload.pid})` : ""}`);
          if (payload.cols && payload.rows) {
            setColsRows({ cols: payload.cols, rows: payload.rows });
          }
        }
        return;
      }

      if (frame.event === "output") {
        const payload = frame.data as TerminalOutputPayload;
        if (payload.session_id && payload.session_id !== effectiveSessionId) {
          return;
        }
        const chunk = payload.data ?? payload.output ?? "";
        if (chunk) {
          rawOutputLogRef.current = appendTerminalLog(rawOutputLogRef.current, chunk);
          setOutputLog((prev) => appendTerminalLog(prev, chunk));
          try {
            termRef.current?.write(chunk);
          } catch {
            // Ignore xterm write errors in headless/jsdom environments.
          }
        }
        return;
      }

      if (frame.event === "exited") {
        const payload = frame.data as TerminalExitedPayload;
        if (!payload.session_id || payload.session_id === effectiveSessionId) {
          setShellStatus(`exited (${payload.exit_code})`);
          finishQuickCommand(UNKNOWN_QUICK_COMMAND_OUTCOME);
        }
      }
    },
    [effectiveSessionId, finishQuickCommand, updateCommandInput],
  );

  // Subscribe to wsClient terminal channel
  useEffect(() => {
    if (!isOwner || !wsClient) {
      return;
    }
    return wsClient.subscribe("terminal", handleIncomingFrame);
  }, [isOwner, wsClient, handleIncomingFrame]);

  // Surface a dropped socket: the PTY output stops, and without this the badge
  // keeps claiming "connected" for a shell nobody can reach.
  useEffect(() => {
    if (!isOwner || !wsClient || typeof wsClient.onStatusChange !== "function") {
      return;
    }
    return wsClient.onStatusChange((connected) => {
      if (!connected) {
        setShellStatus("disconnected — reconnecting");
        finishQuickCommand(UNKNOWN_QUICK_COMMAND_OUTCOME);
      } else {
        // The old PTY's fate is unknown after a drop; ask the operator
        // rather than silently spawning or assuming a shell.
        setShellStatus((prev) =>
          prev.startsWith("disconnected")
            ? "socket restored — press Reconnect / New Shell"
            : prev,
        );
      }
    });
  }, [isOwner, wsClient, finishQuickCommand]);

  // Mount xterm.js and open shell session when Owner
  useEffect(() => {
    if (!isOwner) {
      return;
    }

    let term: TerminalLike | null = null;
    let fitAddon: FitAddonLike | null = null;
    let dataDisposable: { dispose: () => void } | null = null;
    let resizeDisposable: { dispose: () => void } | null = null;

    const isJsdom =
      typeof navigator !== "undefined" && /jsdom/i.test(navigator.userAgent ?? "");

    if (!isJsdom || createTerminalRef.current) {
      try {
        term = createTerminalRef.current
          ? createTerminalRef.current()
          : new Terminal({
              convertEol: true,
              cursorBlink: true,
              fontFamily:
                '"JetBrains Mono", "SFMono-Regular", Consolas, "Liberation Mono", Menlo, monospace',
              fontSize: 13,
              cols: 100,
              rows: 28,
              theme: {
                background: "#0A0D12",
                foreground: "#F1F5F9",
                cursor: "#F59E0B",
              },
            });
        fitAddon = createFitAddonRef.current
          ? createFitAddonRef.current()
          : new FitAddon();
        if (!createFitAddonRef.current) {
          term.loadAddon(fitAddon as FitAddon);
        }
        termRef.current = term;
        fitAddonRef.current = fitAddon;

        if (containerRef.current) {
          term.open(containerRef.current);
          fitAddon.fit();
        }

        dataDisposable = term.onData((data: string) => {
          const payload: TerminalInputPayload = {
            session_id: effectiveSessionId,
            data,
          };
          emitTerminalEvent("input", payload);
        });

        resizeDisposable = term.onResize(({ cols, rows }) => {
          setColsRows({ cols, rows });
          const payload: TerminalResizePayload = {
            session_id: effectiveSessionId,
            cols,
            rows,
          };
          emitTerminalEvent("resize", payload);
        });
      } catch {
        // Degrade gracefully in headless environments where canvas / layout metrics are unavailable.
      }
    }

    const openPayload: TerminalOpenPayload = {
      session_id: effectiveSessionId,
      cwd: effectiveCwd,
      cols: term?.cols ?? 100,
      rows: term?.rows ?? 28,
      command: ["/bin/bash", "-i"],
    };
    // A new session must not inherit the previous session's scrollback.
    rawOutputLogRef.current = "";
    setOutputLog("");
    setShellStatus("connecting");
    emitTerminalEvent("open", openPayload);

    lastColsRef.current = term?.cols ?? 100;
    lastRowsRef.current = term?.rows ?? 28;
    let rafId: number | null = null;

    const syncTerminalFit = (forceEmit = false) => {
      const prevCols = lastColsRef.current;
      try {
        fitAddonRef.current?.fit();
      } catch {
        // Ignore in jsdom.
      }
      const cols = termRef.current?.cols ?? 100;
      const rows = termRef.current?.rows ?? 28;
      if (cols !== prevCols && rawOutputLogRef.current.length > 0) {
        try {
          termRef.current?.reset();
          termRef.current?.write(rawOutputLogRef.current);
        } catch {
          // Ignore in jsdom.
        }
      }
      setColsRows({ cols, rows });
      if (forceEmit || cols !== lastColsRef.current || rows !== lastRowsRef.current) {
        lastColsRef.current = cols;
        lastRowsRef.current = rows;
        const resizePayload: TerminalResizePayload = {
          session_id: effectiveSessionId,
          cols,
          rows,
        };
        emitTerminalEvent("resize", resizePayload);
      }
    };

    const handleWindowResize = () => {
      syncTerminalFit(true);
    };

    window.addEventListener("resize", handleWindowResize);

    let containerObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined" && containerRef.current) {
      containerObserver = new ResizeObserver(() => {
        if (typeof window !== "undefined" && typeof window.requestAnimationFrame === "function") {
          if (rafId !== null) {
            window.cancelAnimationFrame(rafId);
          }
          rafId = window.requestAnimationFrame(() => {
            rafId = null;
            syncTerminalFit(false);
          });
        } else {
          syncTerminalFit(false);
        }
      });
      containerObserver.observe(containerRef.current);
    }

    return () => {
      window.removeEventListener("resize", handleWindowResize);
      if (rafId !== null && typeof window !== "undefined" && typeof window.cancelAnimationFrame === "function") {
        window.cancelAnimationFrame(rafId);
      }
      containerObserver?.disconnect();
      const closePayload: TerminalClosePayload = {
        session_id: effectiveSessionId,
      };
      emitTerminalEvent("close", closePayload);
      try {
        dataDisposable?.dispose();
        resizeDisposable?.dispose();
        term?.dispose();
      } catch {
        // Ignore disposal errors in jsdom.
      }
      termRef.current = null;
      fitAddonRef.current = null;
    };
  }, [isOwner, effectiveSessionId, effectiveCwd, emitTerminalEvent]);

  // Process all new prop-supplied terminalFrames in order (O-4)
  useEffect(() => {
    if (prevSessionForFramesRef.current !== effectiveSessionId) {
      processedFrameCountRef.current = 0;
      prevFirstFrameRef.current = undefined;
      prevSessionForFramesRef.current = effectiveSessionId;
    }
    if (!isOwner || !terminalFrames || terminalFrames.length === 0) {
      processedFrameCountRef.current = 0;
      prevFirstFrameRef.current = undefined;
      return;
    }
    if (
      terminalFrames.length < processedFrameCountRef.current ||
      (processedFrameCountRef.current > 0 &&
        terminalFrames[0] !== prevFirstFrameRef.current)
    ) {
      processedFrameCountRef.current = 0;
    }
    for (let i = processedFrameCountRef.current; i < terminalFrames.length; i += 1) {
      const frame = terminalFrames[i];
      if (frame) {
        handleIncomingFrame(frame);
      }
    }
    processedFrameCountRef.current = terminalFrames.length;
    prevFirstFrameRef.current = terminalFrames[0];
  }, [isOwner, effectiveSessionId, terminalFrames, handleIncomingFrame]);

  const handleReconnect = () => {
    if (!isOwner) {
      return;
    }
    finishQuickCommand(UNKNOWN_QUICK_COMMAND_OUTCOME);
    const closePayload: TerminalClosePayload = {
      session_id: effectiveSessionId,
    };
    emitTerminalEvent("close", closePayload);
    rawOutputLogRef.current = "";
    setOutputLog("");
    try {
      termRef.current?.reset();
      termRef.current?.clear();
      fitAddonRef.current?.fit();
    } catch {
      // Ignore in jsdom.
    }
    const freshCols = termRef.current?.cols ?? colsRows.cols;
    const freshRows = termRef.current?.rows ?? colsRows.rows;
    lastColsRef.current = freshCols;
    lastRowsRef.current = freshRows;
    setColsRows({ cols: freshCols, rows: freshRows });
    const openPayload: TerminalOpenPayload = {
      session_id: effectiveSessionId,
      cwd: effectiveCwd,
      cols: freshCols,
      rows: freshRows,
      command: ["/bin/bash", "-i"],
    };
    setShellStatus("reconnecting");
    emitTerminalEvent("open", openPayload);
  };

  const handleQuickCommandSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!isOwner || !commandInput.trim() || pendingQuickCommandRef.current) {
      return;
    }
    const requestId = `quick-command-${++nextQuickCommandId}`;
    const payload: TerminalInputPayload = {
      session_id: effectiveSessionId,
      request_id: requestId,
      data: `${commandInput}\n`,
    };
    pendingQuickCommandRef.current = {
      requestId,
      sessionId: effectiveSessionId,
      draftRevision: commandDraftRevisionRef.current,
      timeout: setTimeout(
        () => finishQuickCommand(UNKNOWN_QUICK_COMMAND_OUTCOME),
        QUICK_COMMAND_RECEIPT_TIMEOUT_MS,
      ),
    };
    // A remounted pane has no request to match against incoming receipts.
    if (quickCommandDraft) quickCommandDraft.message = UNKNOWN_QUICK_COMMAND_OUTCOME;
    setCommandFeedback({ pending: true, message: "Waiting for terminal input receipt." });
    try {
      if (!emitTerminalEvent("input", payload)) {
        finishQuickCommand("Command not sent. The terminal socket is disconnected.");
      }
    } catch {
      finishQuickCommand(UNKNOWN_QUICK_COMMAND_OUTCOME);
    }
  };

  if (!isOwner) {
    return (
      <section className="fd-pane" data-testid="terminal-pane">
        <div
          style={{
            padding: "8px 12px",
            borderBottom: "1px solid var(--border-subtle)",
            backgroundColor: "var(--bg-surface)",
            flexShrink: 0,
          }}
        >
          <strong
            data-testid="terminal-pane-title"
            style={{ fontSize: "14px", color: "var(--text-primary)" }}
          >
            Terminal
          </strong>
        </div>
        <div
          className="fd-scroll"
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "center",
          }}
        >
          <div
            className="fd-card"
            data-testid="terminal-owner-required"
            style={{
              maxWidth: "480px",
              textAlign: "center",
              padding: "28px 24px",
              display: "flex",
              flexDirection: "column",
              gap: "12px",
              alignItems: "center",
            }}
          >
            <span
              className="fd-badge"
              style={{
                color: "#FCA5A5",
                borderColor: "rgba(239, 68, 68, 0.45)",
                backgroundColor: "rgba(239, 68, 68, 0.14)",
              }}
            >
              Owner Tier Only
            </span>
            <h3 style={{ margin: 0, fontSize: "15px", fontWeight: 700 }}>
              Owner authority required for interactive terminal sessions
            </h3>
            <p style={{ margin: 0, fontSize: "12px", color: "var(--text-secondary)" }}>
              Interactive PTY shell multiplexer sessions on AI-Lab-0 require authenticated Owner
              authority. Pair with a 1-hour code from <code className="fd-mono">fl hub pair</code>{" "}
              or enter your Owner bearer token.
            </p>
            {onOpenPairing && (
              <button
                type="button"
                className="fd-btn fd-btn-primary"
                onClick={onOpenPairing}
              >
                Authenticate as Owner
              </button>
            )}
          </div>
        </div>
      </section>
    );
  }

  return (
    <section className="fd-pane" data-testid="terminal-pane">
      {/* Terminal Toolbar */}
      <div
        style={{
          display: "flex",
          flexDirection: "column",
          gap: "6px",
          padding: "8px 12px",
          borderBottom: "1px solid var(--border-subtle)",
          backgroundColor: "var(--bg-surface)",
          minWidth: 0,
          maxWidth: "100%",
          boxSizing: "border-box",
        }}
      >
        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: "8px" }}>
          <strong
            data-testid="terminal-pane-title"
            style={{ fontSize: "14px", color: "var(--text-primary)" }}
          >
            Terminal
          </strong>
        </div>
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            gap: "8px",
            flexWrap: "wrap",
            minWidth: 0,
            maxWidth: "100%",
          }}
        >
        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: "8px",
            flexWrap: "wrap",
            minWidth: 0,
            maxWidth: "100%",
          }}
        >
          <span className="fd-badge fd-mono">{effectiveSessionId}</span>
          {effectiveCwd && (
            <span
              className="fd-badge fd-mono"
              style={{
                color: "var(--text-muted)",
                maxWidth: "100%",
                overflow: "hidden",
                textOverflow: "ellipsis",
                whiteSpace: "nowrap",
              }}
            >
              {effectiveCwd}
            </span>
          )}
          <span className="fd-badge" data-testid="terminal-status-badge">
            {shellStatus}
          </span>
        </div>

        <div
          style={{
            display: "flex",
            alignItems: "center",
            gap: "6px",
            flexWrap: "wrap",
            minWidth: 0,
            maxWidth: "100%",
          }}
        >
          <button
            type="button"
            className="fd-btn"
            onClick={() => {
              rawOutputLogRef.current = "";
              setOutputLog("");
              try {
                termRef.current?.reset();
                termRef.current?.clear();
              } catch {
                // Ignore
              }
            }}
          >
            Clear
          </button>
          <button
            type="button"
            data-testid="terminal-reconnect-btn"
            className="fd-btn fd-btn-primary"
            onClick={handleReconnect}
          >
            Reconnect / New Shell
          </button>
        </div>
        </div>
      </div>

      {/* Terminal Viewport + Accessible Output Buffer */}
      <div
        className="fd-scroll"
        style={{
          display: "flex",
          flexDirection: "column",
          padding: "8px",
          gap: "8px",
          backgroundColor: "#0A0D12",
          minWidth: 0,
          maxWidth: "100%",
        }}
      >
        <div
          ref={containerRef}
          className="fd-terminal-viewport"
          data-testid="xterm-container"
          style={{
            flex: 1,
            minHeight: "260px",
            minWidth: 0,
            maxWidth: "100%",
            overflow: "hidden",
            boxSizing: "border-box",
            borderRadius: "var(--radius-md)",
            border: "1px solid var(--border-subtle)",
            padding: "6px 10px 6px 6px",
            backgroundColor: "#0A0D12",
            textAlign: "left",
          }}
        />

        <pre
          data-testid="terminal-output-log"
          aria-live="polite"
          className="fd-mono"
          style={{
            margin: 0,
            padding: "10px 12px",
            borderRadius: "var(--radius-md)",
            border: "1px solid var(--border-subtle)",
            backgroundColor: "var(--bg-surface)",
            color: "var(--text-secondary)",
            fontSize: "12px",
            maxHeight: "180px",
            minWidth: 0,
            maxWidth: "100%",
            boxSizing: "border-box",
            overflowX: "hidden",
            overflowY: "auto",
            whiteSpace: "pre-wrap",
            overflowWrap: "anywhere",
            wordBreak: "break-word",
            textAlign: "left",
          }}
        >
          {formatTerminalOutputLog(outputLog) || "Ready for interactive PTY output..."}
        </pre>
      </div>

      {/* Quick Command Input Bar */}
      <form
        onSubmit={handleQuickCommandSubmit}
        style={{
          borderTop: "1px solid var(--border-subtle)",
          backgroundColor: "var(--bg-surface)",
          padding: "8px",
          display: "flex",
          flexDirection: "column",
          gap: "8px",
          alignItems: "flex-start",
        }}
      >
        <input
          type="text"
          aria-label="Shell Command"
          aria-describedby={commandStatusId}
          placeholder="Enter shell command (e.g. fl status)..."
          className="fd-input fd-mono"
          value={commandInput}
          onChange={(e) => {
            commandDraftRevisionRef.current += 1;
            updateCommandInput(e.target.value);
          }}
          style={{ width: "100%", minWidth: 0, boxSizing: "border-box" }}
        />
        <button
          type="submit"
          className="fd-btn fd-btn-primary"
          disabled={commandFeedback.pending || !commandInput.trim()}
          style={{ alignSelf: "flex-start" }}
        >
          Send Command
        </button>
      </form>
      <div
        id={commandStatusId}
        role="status"
        style={{ fontSize: "12px", padding: commandFeedback.message ? "0 8px 8px" : 0, flexShrink: 0 }}
      >
        {commandFeedback.message}
      </div>
    </section>
  );
};
