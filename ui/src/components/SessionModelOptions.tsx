import { useState } from "react";
import type { VendorCatalogResponse } from "../types/api";

const labelStyle = {
  display: "block",
  fontSize: "11px",
  fontWeight: 600,
  color: "var(--text-muted)",
  marginBottom: "4px",
  textTransform: "uppercase",
} as const;

interface SessionModelOptionsProps {
  catalog: VendorCatalogResponse | null;
  loading: boolean;
  error: string | null;
  model: string;
  effort: string;
  disabled: boolean;
  feedback?: string | null;
  onChange: (model: string, effort: string) => void;
}

export function SessionModelOptions({
  catalog,
  loading,
  error,
  model,
  effort,
  disabled,
  feedback,
  onChange,
}: SessionModelOptionsProps) {
  const [pending, setPending] = useState<{
    catalog: VendorCatalogResponse;
    model: string;
    currentModel: string;
    currentEffort: string;
  } | null>(null);
  const models = catalog?.models ?? [];
  const pendingModel = pending?.catalog === catalog && pending?.currentModel === model
    && pending.currentEffort === effort ? pending.model : null;
  const current = models.find((entry) => entry.id === model);
  const selectedModel = pendingModel ?? model;
  const selected = models.find((entry) => entry.id === selectedModel);
  const selectedEffort = pendingModel ? "" : effort;
  const efforts = selected?.efforts ?? [];
  const canEdit = !disabled && !loading && !error;
  const status = loading
    ? "Loading the model catalog."
    : !catalog || error
      ? "The model catalog is unavailable."
      : models.length === 0
        ? "The catalog offers no models."
        : null;
  const selectionFeedback = pendingModel ? "Choose a thinking level for this model." : feedback;

  return (
    <>
      <div style={{ minWidth: 0 }}>
        <label htmlFor="fd-agent-settings-model" style={labelStyle}>Session Model</label>
        <select
          id="fd-agent-settings-model"
          data-testid="session-model-select"
          className="fd-select fd-mono"
          disabled={!canEdit || models.length === 0}
          value={selectedModel}
          onChange={(event) => {
            const next = models.find((entry) => entry.id === event.target.value);
            if (!canEdit || !next) return;
            if (next.id === model) {
              setPending(null);
              return;
            }
            const nextEffort = next.efforts.find((entry) => entry.id === effort)?.id ?? "";
            if (next.effort_required && !nextEffort) {
              if (catalog && next.efforts.length > 0) {
                setPending({ catalog, model: next.id, currentModel: model, currentEffort: effort });
              }
              return;
            }
            setPending(null);
            onChange(next.id, nextEffort);
          }}
          style={{ width: "100%", minWidth: 0 }}
        >
          {!model && <option value="" disabled>Current model unknown</option>}
          {model && !current && (
            <option value={model} disabled>{model} (current, unavailable)</option>
          )}
          {models.map((entry) => (
            <option
              key={entry.id}
              value={entry.id}
              disabled={entry.effort_required && entry.efforts.length === 0}
            >
              {entry.label ?? entry.id}
            </option>
          ))}
        </select>
      </div>
      <div style={{ minWidth: 0 }}>
        <label htmlFor="fd-agent-settings-thinking" style={labelStyle}>Thinking Level</label>
        <select
          id="fd-agent-settings-thinking"
          data-testid="session-thinking-select"
          className="fd-select fd-mono"
          disabled={!canEdit || efforts.length === 0}
          value={selectedEffort}
          onChange={(event) => {
            const next = efforts.find((entry) => entry.id === event.target.value);
            if (!canEdit || !selected || !next) return;
            setPending(null);
            onChange(selected.id, next.id);
          }}
          style={{ width: "100%", minWidth: 0 }}
        >
          {!selectedEffort && (
            <option value="" disabled>
              {efforts.length > 0 ? "Select a thinking level" : "No thinking levels available"}
            </option>
          )}
          {selectedEffort && !efforts.some((entry) => entry.id === selectedEffort) && (
            <option value={selectedEffort} disabled>{selectedEffort} (current, unavailable)</option>
          )}
          {efforts.map((entry) => (
            <option key={entry.id} value={entry.id}>
              {entry.label ?? entry.id}{entry.id === selected?.default_effort ? " (catalog default)" : ""}
            </option>
          ))}
        </select>
      </div>
      {selectionFeedback !== undefined && (
        <div role="status" aria-live="polite" data-testid="model-switch-feedback"
          style={{ gridColumn: "1 / -1", color: "var(--text-secondary)", fontSize: "12px" }}>
          {selectionFeedback}
        </div>
      )}
      {status && (
        <div role="status" aria-label="Model catalog status"
          style={{ gridColumn: "1 / -1", color: "var(--text-secondary)", fontSize: "12px" }}>
          {status}
        </div>
      )}
    </>
  );
}
