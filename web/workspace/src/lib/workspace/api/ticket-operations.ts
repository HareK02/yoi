import type { WorkspaceTag } from "#lib/generated/ticket-api.ts";
import { parseWorkspaceTag } from "./ticket-browser.ts";

export function parseTags(value: unknown): WorkspaceTag[] {
  if (!Array.isArray(value) || value.length > 1000) {
    throw new Error("Tag list is invalid or unbounded");
  }
  return value.map((tag, index) => parseWorkspaceTag(tag, `Tags[${index}]`));
}
export type ObservedOperation = Readonly<
  { path: string; method: "POST" | "PUT" | "DELETE"; body?: string }
>;
// Keep the exact serialized input and comparison subject for explicit retry. A new
// observation must never silently rebase an ambiguous operation onto a newer observation.
export function observeOperation(
  path: string,
  method: ObservedOperation["method"],
  body?: unknown,
): ObservedOperation {
  return Object.freeze({
    path,
    method,
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}
export function operationError(error: unknown): string {
  const text = error instanceof Error ? error.message : String(error);
  if (/\(409\)/.test(text)) {
    return `Stale observation / conflict. Refresh and reconcile; do not overwrite or retry as a new operation. ${text}`;
  }
  if (/\(401\)|\(403\)/.test(text)) {
    return `Permission denied. No access was granted. ${text}`;
  }
  if (/\(404\)/.test(text)) {
    return `Resource unavailable. ${text}`;
  }
  if (/\(400\)|\(422\)/.test(text)) return `Input rejected. ${text}`;
  return `Outcome unknown. This may already be saved; retain the same operation key for exact retry. ${text}`;
}
