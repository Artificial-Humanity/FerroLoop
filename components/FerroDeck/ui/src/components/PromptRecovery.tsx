import { useEffect, useId, useRef, useState } from "react";
import { HubApiError, type HubApiClient } from "../api/client";
import type { PromptRecoveryItem } from "../types/api";
import "./PromptRecovery.css";

const OWNER_ACCESS = "Owner access is required. Refresh recovery to check access.";

function statusLabel(state: string) {
  switch (state) {
    case "pending": return "Pending draft";
    case "refused": return "Delivery refused";
    case "unconfirmed": return "Delivery unconfirmed";
    default: return "Delivery status unavailable";
  }
}

function dismissalError(status?: number) {
  switch (status) {
    case 401:
    case 403: return OWNER_ACCESS;
    case 404: return "This recovery item changed or is no longer available. Refresh recovery to review the latest items.";
    case 409: return "This recovery item is being processed. Refresh recovery before reviewing it again.";
    default: return "Could not confirm dismissal. Refresh recovery to check whether the item is still present.";
  }
}

function ItemDetails({ item, id }: { item: PromptRecoveryItem; id?: string }) {
  return (
    <div id={id} className="fd-prompt-recovery-item-details">
      <p className="fd-prompt-recovery-meta">
        <strong>{statusLabel(item.delivery_state)}</strong>
        <span>{item.kind === "direct" ? "Direct prompt" : "Queued prompt"}</span>
      </p>
      <p>Original session <code>{item.session_id}</code></p>
      {item.prompt !== undefined && <p className="fd-prompt-recovery-text">{item.prompt}</p>}
    </div>
  );
}

export function PromptRecovery({ apiClient, isCurrentAuthentication }: {
  apiClient: HubApiClient;
  isCurrentAuthentication: () => boolean;
}) {
  const id = useId();
  const panelRef = useRef<HTMLDialogElement>(null);
  const confirmationRef = useRef<HTMLDialogElement>(null);
  const refreshButtonRef = useRef<HTMLButtonElement>(null);
  const cancelButtonRef = useRef<HTMLButtonElement>(null);
  const readRequest = useRef<AbortController | null>(null);
  const dismissingRef = useRef(false);
  const [items, setItems] = useState<PromptRecoveryItem[] | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [candidate, setCandidate] = useState<PromptRecoveryItem | null>(null);
  const [dismissing, setDismissing] = useState(false);

  useEffect(() => () => readRequest.current?.abort(), []);

  const refresh = async () => {
    if (!isCurrentAuthentication() || readRequest.current || dismissingRef.current) return;
    const request = new AbortController();
    readRequest.current = request;
    setItems(null);
    setLoading(true);
    setNotice("");
    setError("");
    const canApply = () => panelRef.current?.open && isCurrentAuthentication() && readRequest.current === request;
    try {
      const snapshot = await apiClient.getPromptRecovery(request.signal);
      if (canApply()) setItems(snapshot);
    } catch (error) {
      if (!canApply()) return;
      const status = error instanceof HubApiError ? error.status : undefined;
      if (status === 401 || status === 403) setError(OWNER_ACCESS);
      else if (status === 404) setError("Prompt recovery is unavailable on this Hub.");
      else setError("Could not load prompt recovery. Use Refresh recovery to try again.");
    } finally {
      if (canApply()) setLoading(false);
      if (readRequest.current === request) readRequest.current = null;
    }
  };

  const clearPanel = () => {
    if (panelRef.current?.open) return;
    readRequest.current?.abort();
    readRequest.current = null;
    setItems(null);
    setLoading(false);
    setNotice("");
    setError("");
  };

  const open = () => {
    if (!panelRef.current || panelRef.current.open || !isCurrentAuthentication()) return;
    clearPanel();
    panelRef.current.showModal();
    void refresh();
  };

  const reviewDismissal = (item: PromptRecoveryItem) => {
    if (!confirmationRef.current || confirmationRef.current.open || dismissingRef.current || error || !isCurrentAuthentication()) return;
    setCandidate(item);
    confirmationRef.current.showModal();
    cancelButtonRef.current?.focus();
  };

  const dismiss = async () => {
    const confirmation = confirmationRef.current;
    if (!candidate || !confirmation?.open || dismissingRef.current || !isCurrentAuthentication()) return;
    dismissingRef.current = true;
    setDismissing(true);
    setNotice("");
    confirmation.close();
    refreshButtonRef.current?.focus();
    const canApply = () => panelRef.current?.open && isCurrentAuthentication();
    try {
      await apiClient.dismissPromptRecovery(candidate.id);
      if (canApply()) {
        setItems((prior) => prior?.filter((item) => item.id !== candidate.id) ?? null);
        setNotice("Recovery item dismissed.");
      }
    } catch (error) {
      if (canApply()) {
        const status = error instanceof HubApiError ? error.status : undefined;
        if (status === 401 || status === 403) setItems(null);
        setError(dismissalError(status));
      }
    } finally {
      dismissingRef.current = false;
      if (panelRef.current && isCurrentAuthentication()) setDismissing(false);
    }
  };

  return (
    <>
      <button type="button" className="fd-btn" aria-haspopup="dialog" onClick={open}>
        Prompt recovery
      </button>
      <dialog ref={panelRef} className="fd-prompt-recovery-dialog" aria-labelledby={`${id}-title`}
        aria-describedby={`${id}-scope`} onClose={clearPanel}>
        <header className="fd-prompt-recovery-header">
          <h1 id={`${id}-title`}>Prompt recovery</h1>
          <button type="button" className="fd-btn" onClick={() => panelRef.current?.close()}>Close</button>
        </header>
        <p id={`${id}-scope`}>Review prompts by original session. Unconfirmed prompts may already have reached the agent.</p>
        <div className="fd-prompt-recovery-actions">
          <button type="button" className="fd-btn" ref={refreshButtonRef} aria-disabled={loading || dismissing}
            onClick={() => void refresh()}>Refresh recovery</button>
        </div>
        {loading && <p>Loading recovery items…</p>}
        {dismissing ? <p role="status">Waiting for the Hub to confirm dismissal.</p> : notice && <p role="status">{notice}</p>}
        {error && <p className="fd-prompt-recovery-error" role="alert">{error}</p>}
        {items?.length === 0 && <p>No prompts to review.</p>}
        {items && items.length > 0 && (
          <ul className="fd-prompt-recovery-list" role="list" aria-label="Recovery items">
            {items.map((item, index) => (
              <li key={item.id}>
                <ItemDetails item={item} id={`${id}-item-${index}`} />
                <button type="button" className="fd-btn" aria-describedby={`${id}-item-${index}`}
                  onClick={() => reviewDismissal(item)} disabled={!!error || dismissing}>Dismiss</button>
              </li>
            ))}
          </ul>
        )}
      </dialog>
      <dialog ref={confirmationRef} className="fd-prompt-recovery-dialog fd-prompt-recovery-confirm"
        aria-labelledby={`${id}-confirm-title`} aria-describedby={`${id}-confirm-effect`}
        onClose={() => { if (!confirmationRef.current?.open) setCandidate(null); }}>
        <h1 id={`${id}-confirm-title`}>Dismiss recovery item?</h1>
        <p id={`${id}-confirm-effect`}>Dismissal removes only this recovery record. Any prompt already delivered can still run.</p>
        {candidate && <ItemDetails item={candidate} />}
        <div className="fd-prompt-recovery-actions">
          <button type="button" className="fd-btn" ref={cancelButtonRef}
            onClick={() => confirmationRef.current?.close()}>Cancel</button>
          <button type="button" className="fd-btn fd-prompt-recovery-danger"
            onClick={() => void dismiss()}>Dismiss item</button>
        </div>
      </dialog>
    </>
  );
}
