import { validSessionSnapshotEntry } from "#lib/generated/protocol-validator.ts";
import type { SessionHistoryPage } from "#lib/generated/protocol.ts";
import {
  discardBody,
  readBoundedText,
  ResponseByteLimitError,
  ResponseTextDecodeError,
} from "../api/response-body.ts";
import { parseUnambiguousJson } from "../failure/receive.ts";
import { CONSOLE_HISTORY_PAGE_TURNS } from "./history.ts";

const unavailable = {
  retention_missing: "No retained history is available.",
  active_pointer_missing: "The active history reference is unavailable.",
  corrupt_log: "The history log is corrupt.",
  migration_required: "History requires migration.",
  retention_expired: "History retention has expired.",
  storage_unavailable: "History storage is unavailable.",
  invalid_cursor: "The history cursor is invalid.",
  resource_limit: "This history page exceeds the resource limit.",
  unsupported: "History paging is not supported by this Runtime.",
};

const failures = {
  history_dispatch_failed: [503, "server", "History request could not start."],
  history_execution_failed: [
    503,
    "server",
    "History request failed on the server.",
  ],
  history_setup_failed: [
    503,
    "request",
    "History request could not be prepared.",
  ],
  history_connect_failed: [
    502,
    "request",
    "Could not connect to read history.",
  ],
  history_transport_failed: [
    502,
    "request",
    "History request failed in transit.",
  ],
  history_timeout: [504, "request", "History request timed out."],
  history_interrupted: [502, "response", "History response was interrupted."],
  history_response_limit: [
    502,
    "response",
    "History response exceeded the size limit.",
  ],
  history_invalid_response: [502, "response", "Invalid history response."],
  history_rejected: [502, "response", "History request was rejected."],
  history_runtime_failed: [502, "runtime", "Runtime could not read history."],
} as const;

function record(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}
function id(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}
function turn(value: unknown): boolean {
  return record(value) && id(value.turn_id) && Array.isArray(value.entries) &&
    value.entries.length > 0 &&
    value.entries.every((entry) =>
      validSessionSnapshotEntry(entry) && id(entry.entry_id)
    ) &&
    value.entries[0].entry_id === value.turn_id;
}
function validPage(
  value: unknown,
  cursor: string | null,
): value is SessionHistoryPage {
  if (!record(value) || !id(value.session_id) || !id(value.lineage_id)) {
    return false;
  }
  const parent = value.parent_lineage;
  const ancestors = value.compact_ancestor_lineage_ids;
  return (ancestors === undefined ||
    (Array.isArray(ancestors) && ancestors.every(id))) &&
    (parent == null || (record(parent) && id(parent.lineage_id) &&
      (parent.adopted_through_turn == null ||
        turn(parent.adopted_through_turn)))) &&
    Array.isArray(value.turns) &&
    value.turns.length <= CONSOLE_HISTORY_PAGE_TURNS &&
    value.turns.every(turn) &&
    (value.has_more === true
      ? value.turns.length > 0 && id(value.next_cursor) &&
        value.next_cursor !== cursor
      : value.has_more === false && value.next_cursor == null);
}

function publicFailure(payload: unknown, status: number): string | null {
  if (
    !record(payload) || Object.keys(payload).length !== 1 ||
    !record(payload.error)
  ) return null;
  const detail = payload.error;
  const { code, message, stage, correlation_id } = detail;
  const hasLegacyReference = Object.hasOwn(detail, "correlation_id");
  if (
    !id(code) || !Object.hasOwn(failures, code) || !id(message) ||
    Object.keys(detail).length !== (hasLegacyReference ? 4 : 3) ||
    (hasLegacyReference &&
      (!id(correlation_id) ||
        !/^[\da-f]{8}-[\da-f]{4}-4[\da-f]{3}-[89ab][\da-f]{3}-[\da-f]{12}$/
          .test(
            correlation_id,
          )))
  ) return null;
  const [expected, boundary, text] = failures[code as keyof typeof failures];
  if (status !== expected) return null;
  const reason = code === "history_timeout" && stage === "response"
    ? "History response timed out."
    : stage === boundary
    ? text
    : null;
  if (reason === null) return null;
  // Older Servers supplied a reference for their own log; newer ones need none.
  return hasLegacyReference ? `${reason} Reference: ${correlation_id}` : reason;
}

// Only a complete, target-bound success can assert availability. Neither
// arbitrary upstream messages nor exceptions are safe to put in the Console.
export async function receiveHistoryPage(
  response: Response,
  target: { runtimeId: string; workerId: string },
  cursor: string | null,
): Promise<{ page: SessionHistoryPage } | { error: string }> {
  const status = response.status;
  const invalid = { error: "Invalid history response." };
  const fallback = { error: `History request failed (HTTP ${status}).` };
  if (
    response.redirected ||
    !/^application\/json(?:\s*;\s*charset\s*=\s*"?utf-8"?)?$/i.test(
      response.headers.get("content-type")?.trim() ?? "",
    ) || ![200, 502, 503, 504].includes(status)
  ) {
    await discardBody(response.body);
    return status === 200 ? invalid : fallback;
  }
  let text: string;
  try {
    text = await readBoundedText(
      response,
      status === 200 ? 16 * 1024 * 1024 : 8192,
      15000,
    );
  } catch (error) {
    if (error instanceof ResponseTextDecodeError) return invalid;
    return {
      error: error instanceof ResponseByteLimitError
        ? "History response exceeded the size limit."
        : "History response was interrupted.",
    };
  }
  try {
    const body = parseUnambiguousJson(text);
    if (status !== 200) {
      return { error: publicFailure(body, status) ?? fallback.error };
    }
    if (
      !record(body) || !record(body.subject) ||
      body.subject.kind !== "runtime_worker" ||
      Object.keys(body.subject).length !== 3 ||
      body.subject.runtime_id !== target.runtimeId ||
      body.subject.worker_id !== target.workerId
    ) return invalid;
    if (
      body.availability === "page" && Object.keys(body).length === 3 &&
      validPage(body.page, cursor)
    ) return { page: body.page };
    if (
      body.availability === "unavailable" && Object.keys(body).length === 4 &&
      id(body.message) && id(body.reason) &&
      Object.hasOwn(unavailable, body.reason)
    ) {
      return { error: unavailable[body.reason as keyof typeof unavailable] };
    }
    return invalid;
  } catch {
    return status === 200 ? invalid : fallback;
  }
}
