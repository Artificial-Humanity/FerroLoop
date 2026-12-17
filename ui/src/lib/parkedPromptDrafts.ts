import type { PromptAttachment, SavedPromptAttachment } from "../types/api";

export interface ParkedPromptDraft {
  id: string;
  sessionId: string;
  epoch: string;
  text: string;
  queuedText: string;
  files: Pick<SavedPromptAttachment, "name" | "media_type" | "url">[];
  recovery?: "hub_restarted" | "session_replaced" | "refused" | "submission_refused" | "submission_unconfirmed";
  /** A POST without a queue receipt has no Hub file references to recover. */
  attachmentCount?: number;
  attachments?: PromptAttachment[];
  savedAt?: number;
  /** View-only metadata carried by the current Hub snapshot. */
  retainedByHub?: true;
  /** The browser may have the only remaining copy after a restore deletes the Hub row. */
  stagedForRestore?: true;
  refusalDetail?: string | null;
}

export interface RestoredParkedPrompt {
  restoredTo: string;
  promptText: string;
  attachments: PromptAttachment[];
}

const PARKED_DRAFT_PREFIX = "ferrodeck.parked.";
// A restore can have the only complete copy once the Hub receives DELETE.
const DURABLE_RESTORE_PREFIX = "ferrodeck.queue-restore.";
const MAX_RECOVERY_DRAFTS = 128;

export function parkedPromptDraftScope(hub: string, owner: string, seat: string): string {
  return `${PARKED_DRAFT_PREFIX}${encodeURIComponent(JSON.stringify([hub, owner, seat]))}.`;
}

const memory = new Map<string, ParkedPromptDraft>();
// Retain at most one maximum-size request's worth of encoded, unsaved uploads.
const MAX_UNSAVED_ATTACHMENT_CHARS = 24 * 1024 * 1024;

function attachmentChars(attachments: PromptAttachment[] = []): number {
  return attachments.reduce((count, file) => count + file.data_base64.length, 0);
}

function readStoredDraft(key: string): unknown {
  try {
    const value = window.localStorage.getItem(key);
    return value ? JSON.parse(value) : null;
  } catch {
    // One unreadable backup must not hide any of the other drafts.
    return null;
  }
}

function readStoredDrafts(prefix: string): Map<string, unknown> {
  const entries = new Map<string, unknown>();
  try {
    for (let index = 0; index < window.localStorage.length; index++) {
      const key = window.localStorage.key(index);
      if (!key?.startsWith(prefix)) continue;
      const value = readStoredDraft(key);
      if (value) entries.set(key, value);
    }
  } catch {
    // The in-tab copy remains available when browser storage is disabled.
  }
  return entries;
}

function asParkedPromptDraft(value: unknown): ParkedPromptDraft | undefined {
  const draft = value as ParkedPromptDraft | null;
  if (draft?.id && draft.epoch && draft.sessionId && typeof draft.text === "string" && Array.isArray(draft.files)) {
    return draft;
  }
  return undefined;
}

function readParkedPromptDraftEntries(scope: string): Map<string, ParkedPromptDraft> {
  const drafts = new Map<string, ParkedPromptDraft>();
  for (const [key, value] of readStoredDrafts(scope)) {
    const draft = asParkedPromptDraft(value);
    if (draft) drafts.set(key, draft);
  }
  for (const [key, draft] of memory) {
    if (key.startsWith(scope)) drafts.set(key, draft);
  }
  for (const [storageKey, value] of readStoredDrafts(DURABLE_RESTORE_PREFIX + scope)) {
    const key = storageKey.slice(DURABLE_RESTORE_PREFIX.length);
    const draft = asParkedPromptDraft(value);
    if (draft) drafts.set(key, draft);
    else drafts.delete(key); // This draft may already be in the composer.
  }
  return drafts;
}

export function readParkedPromptDrafts(scope: string): ParkedPromptDraft[] {
  return [...readParkedPromptDraftEntries(scope).values()];
}

export function stageParkedPromptRestore(scope: string, draft: ParkedPromptDraft): string | null {
  const key = `${scope}${draft.epoch}.${draft.id}`;
  const storageKey = DURABLE_RESTORE_PREFIX + key;
  if (readRestoredParkedPrompt(storageKey)) return null;
  const { retainedByHub: _retainedByHub, ...content } = draft;
  const saved: ParkedPromptDraft = { ...content, savedAt: Date.now(), stagedForRestore: true };
  try {
    window.localStorage.setItem(storageKey, JSON.stringify(saved));
    removeParkedDraft(key);
    return storageKey;
  } catch {
    return null;
  }
}

function asRestoredParkedPrompt(value: unknown): RestoredParkedPrompt | null {
  const draft = value as RestoredParkedPrompt | null;
  return draft && typeof draft.restoredTo === "string" &&
    typeof draft.promptText === "string" && Array.isArray(draft.attachments) ? draft : null;
}

export function findRestoredParkedPrompt(scope: string, target: string): string | null {
  for (const [key, value] of readStoredDrafts(DURABLE_RESTORE_PREFIX + scope)) {
    const draft = asRestoredParkedPrompt(value);
    if (draft?.restoredTo === target && (draft.promptText || draft.attachments.length)) return key;
  }
  return null;
}

export function readRestoredParkedPrompt(key: string): RestoredParkedPrompt | null {
  return asRestoredParkedPrompt(readStoredDraft(key));
}

export function saveRestoredParkedPrompt(key: string, draft: RestoredParkedPrompt): void {
  // Replacing the staged record in place needs room for only one set of attachments.
  window.localStorage.setItem(key, JSON.stringify(draft));
}

function removeParkedDraft(key: string): void {
  memory.delete(key);
  try {
    window.localStorage.removeItem(key);
  } catch {
    // Browser storage may be disabled.
  }
}

export function clearParkedPromptDrafts(): void {
  for (const key of memory.keys()) {
    if (key.startsWith(PARKED_DRAFT_PREFIX)) memory.delete(key);
  }
  try {
    for (let index = window.localStorage.length - 1; index >= 0; index--) {
      const key = window.localStorage.key(index);
      if (key?.startsWith(PARKED_DRAFT_PREFIX)) window.localStorage.removeItem(key);
    }
  } catch {
    // Browser storage may be disabled.
  }
}

export function writeParkedPromptDraft(scope: string, draft: ParkedPromptDraft, remove = false): void {
  const key = `${scope}${draft.epoch}.${draft.id}`;
  if (remove) {
    removeParkedDraft(key);
    const stagedKey = DURABLE_RESTORE_PREFIX + key;
    if (asParkedPromptDraft(readStoredDraft(stagedKey))) removeParkedDraft(stagedKey);
    return;
  }
  const { attachments, ...saved } = { ...draft, savedAt: Date.now() };
  memory.delete(key);
  let keepAttachments = false;
  if (attachments?.length) {
    let chars = attachmentChars(attachments);
    for (const other of memory.values()) chars += attachmentChars(other.attachments);
    keepAttachments = chars <= MAX_UNSAVED_ATTACHMENT_CHARS;
  }
  memory.set(key, keepAttachments ? { ...saved, attachments } : saved);
  try {
    window.localStorage.setItem(key, JSON.stringify(saved));
  } catch {
    // Keep the in-tab copy if the browser cannot save the backup.
  }
  if (saved.recovery) {
    const recovered = [...readParkedPromptDraftEntries(PARKED_DRAFT_PREFIX)]
      .filter(([, entry]) => entry.recovery && !entry.stagedForRestore)
      .sort(([, left], [, right]) => (left.savedAt ?? 0) - (right.savedAt ?? 0));
    for (const [oldest] of recovered.slice(0, Math.max(0, recovered.length - MAX_RECOVERY_DRAFTS))) {
      removeParkedDraft(oldest);
    }
  }
}
