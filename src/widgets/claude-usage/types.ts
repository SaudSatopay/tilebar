/** Payload of `widget:claude-usage` — Rust `ClaudeUsage` (Task 15 replaces this with its ts-rs binding). */
export interface ClaudeUsage {
  status: ClaudeStatus;
  session: Limit | null;
  weekly: Limit | null;
  top_model: ModelTokens | null;
  /** unix ms */
  updated_at: number | null;
}

/** Rust `ClaudeStatus` (snake_case on the wire). */
export type ClaudeStatus = 'ok' | 'signed_out' | 'expired' | 'error';

/** Rust `Limit`. */
export interface Limit {
  /** 0..=100 */
  percent: number;
  /** unix ms */
  resets_at: number;
}

/** Rust `ModelTokens`: the week's most-used model (display name, e.g. "Opus 5.5") and its tokens. */
export interface ModelTokens {
  model: string;
  tokens: number;
}
