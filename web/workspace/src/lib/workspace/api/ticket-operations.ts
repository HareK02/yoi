import { HttpResponseError } from "#lib/workspace/api/http.ts";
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
  const status = error instanceof HttpResponseError ? error.status : undefined;
  const context = status === 409
    ? "Stale observation / conflict. "
    : status === 401 || status === 403
    ? "Permission denied. "
    : status === 404
    ? "Resource unavailable. "
    : "";
  return `${context}Outcome unknown. This may already be saved; refresh and reconcile. ${text}`;
}
