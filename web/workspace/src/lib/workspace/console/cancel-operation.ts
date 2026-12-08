import type { WorkerCommandKind } from "#lib/generated/protocol.ts";
import type {
  WorkerCancelRequest,
  WorkerCancelResult,
  WorkerCancelStage,
} from "#lib/generated/runtime-api.ts";
import { readBoundedJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import {
  parseRuntimeControl,
  parseWorkerCommandResult,
  runtimeControlCategory,
  runtimeControlHttpError,
  RuntimeControlHttpError,
  type RuntimeControlCause,
} from "#lib/workspace/failure/runtime-control.ts";

export const CANCEL_RESULT_MAX_BYTES = 64 * 1024;
export type CancelTarget = { workspaceId: string; runtimeId: string; workerId: string };
export type CancelOperation = {
  readonly targetKey: string;
  readonly path: string;
  readonly request: Readonly<WorkerCancelRequest>;
  /** Serialize once: reconciliation must retain the exact request, including its fence. */
  readonly body: string;
};
export type CancelCommandEvidence = {
  kind: "acknowledged" | "unconfirmed" | "not_delivered";
  command: WorkerCommandKind;
  commandId: number | null;
  disposition: string | null;
};
export type CancelResultView = Pick<WorkerCancelResult, "request_id" | "replayed"> & {
  state: WorkerCancelResult["outcome"]["state"];
  cause: RuntimeControlCause | null;
  stage: WorkerCancelStage | null;
  command: CancelCommandEvidence | null;
  recordingFailure: RuntimeControlCause | null;
};

export function cancelTargetKey(target: CancelTarget): string {
  return JSON.stringify([target.workspaceId, target.runtimeId, target.workerId]);
}

function exactString(value: unknown, max: number): string {
  if (typeof value !== "string" || !value.trim() ||
    new TextEncoder().encode(value).length > max || /[\u0000-\u001f\u007f-\u009f]/u.test(value)) {
    throw new Error("Invalid cancellation contract");
  }
  return value;
}

export function createCancelOperation(
  target: CancelTarget,
  observationToken: string,
  requestId: string,
): CancelOperation {
  const request: Readonly<WorkerCancelRequest> = Object.freeze({
    request_id: exactString(requestId, 512),
    expected_observation_token: exactString(observationToken, 512),
    reason: null,
  });
  return Object.freeze({
    targetKey: cancelTargetKey(target),
    path: workspaceApiPath(target.workspaceId,
      `/runtimes/${encodeURIComponent(target.runtimeId)}/workers/${encodeURIComponent(target.workerId)}/cancel`),
    request,
    body: JSON.stringify(request),
  });
}

export function cancelOperationPath(operation: CancelOperation, lookupOnly: boolean): string {
  return `${operation.path}${lookupOnly ? "/outcome" : ""}`;
}

export function cancelRequestInit(operation: CancelOperation): RequestInit {
  return {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": "application/json", accept: "application/json" },
    body: operation.body,
  };
}

function object(value: unknown): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("Invalid cancellation response");
  }
  return value as Record<string, unknown>;
}

function commandEvidence(value: unknown): CancelCommandEvidence | null {
  if (value === undefined || value === null) return null;
  const evidence = parseWorkerCommandResult(value);
  if (evidence.kind === "acknowledged") {
    return {
      kind: evidence.kind,
      command: evidence.acknowledgement.command,
      commandId: evidence.acknowledgement.command_id,
      disposition: evidence.acknowledgement.disposition,
    };
  }
  return { kind: evidence.kind, command: evidence.command, commandId: evidence.command_id, disposition: null };
}

export function parseCancelResult(value: unknown, requestId: string): CancelResultView {
  const raw = object(value);
  if (raw.request_id !== requestId || typeof raw.replayed !== "boolean") {
    throw new Error("Cancellation response identity mismatch");
  }
  exactString(raw.request_id, 512);
  const outcome = object(raw.outcome);
  const state = outcome.state;
  if (!["accepted", "already_stopped", "rejected", "unconfirmed", "not_found"].includes(String(state))) {
    throw new Error("Unsupported cancellation outcome");
  }
  let cause: RuntimeControlCause | null = null;
  let stage: WorkerCancelStage | null = null;
  if (state === "rejected" || state === "unconfirmed") {
    cause = parseRuntimeControl(outcome.cause).control ?? null;
    if (!cause || !["admission", "execution_lookup", "controller_admission", "command_observation"].includes(String(outcome.stage))) {
      throw new Error("Unsupported cancellation cause or stage");
    }
    stage = outcome.stage as WorkerCancelStage;
  }
  const allowed = new Set(state === "rejected" || state === "unconfirmed"
    ? ["state", "cause", "stage", "command"]
    : state === "accepted" ? ["state", "command"] : ["state"]);
  const recordingFailure = raw.recording_failure == null ? null : parseRuntimeControl(raw.recording_failure).control ?? null;
  if (raw.recording_failure != null && (!recordingFailure || raw.replayed || state === "not_found")) {
    throw new Error("Invalid cancellation recording evidence");
  }
  if (Object.keys(raw).some((key) => !["request_id", "replayed", "outcome", "recording_failure"].includes(key)) ||
    Object.keys(outcome).some((key) => !allowed.has(key))) {
    throw new Error("Invalid cancellation response fields");
  }
  if (state === "not_found" && raw.replayed) {
    throw new Error("Missing cancellation result cannot be a replay");
  }
  const command = state === "not_found" || state === "already_stopped" ? null : commandEvidence(outcome.command);
  if (state === "accepted" && (command?.kind !== "acknowledged" || command.command !== "cancel" || command.disposition !== "accepted")) {
    throw new Error("Cancellation acceptance lacks matching admission evidence");
  }
  if (state === "rejected" && (runtimeControlCategory(cause!) === "unknown" ||
    command?.kind === "unconfirmed" || (command !== null && command.command !== "cancel") || command?.disposition === "accepted")) {
    throw new Error("Unconfirmed cancellation cannot be reported as rejected");
  }
  if (state === "unconfirmed" && command?.kind === "acknowledged" && command.command === "cancel") {
    throw new Error("Incoherent cancellation observation");
  }
  return {
    request_id: requestId,
    replayed: raw.replayed,
    state: state as CancelResultView["state"],
    cause,
    stage,
    command,
    recordingFailure,
  };
}

export async function readCancelObservationToken(response: Response): Promise<string> {
  if (!response.ok) throw await runtimeControlHttpError(response);
  const details = object(await readBoundedJson(response, CANCEL_RESULT_MAX_BYTES));
  return exactString(details.restore_observation_token, 512);
}

export async function readCancelResult(response: Response, requestId: string): Promise<CancelResultView> {
  if (!response.ok) throw await runtimeControlHttpError(response);
  return parseCancelResult(await readBoundedJson(response, CANCEL_RESULT_MAX_BYTES), requestId);
}

export function cancelResultMessage(result: CancelResultView): string {
  const replay = result.recordingFailure
    ? ` Final recording failed or is unconfirmed: ${result.recordingFailure}. This response preserves observed admission, not a saved receipt; lookup may still contain earlier unknown evidence. Do not resend cancellation.`
    : result.replayed ? " Saved result." : "";
  const command = result.command
    ? ` Command ${result.command.commandId ?? "ID unavailable"}${result.command.command === "cancel" ? "" : ` (${result.command.command}, not Cancel evidence)`}: ${result.command.disposition ?? result.command.kind}.`
    : " No command evidence returned.";
  switch (result.state) {
    case "already_stopped":
      return `Worker was already stopped at this request.${replay} No Cancel command was issued; this is not proof that an earlier cancellation succeeded or that cleanup completed.`;
    case "accepted":
      return `Cancellation admission accepted.${replay}${command} Actual turn termination, Session cleanup and Ticket release are not established by this receipt.`;
    case "rejected":
      return `Cancellation rejected: ${result.cause} at ${result.stage}.${replay}${command}`;
    case "unconfirmed":
      return `Cancellation unconfirmed: ${result.cause} at ${result.stage}.${replay}${command} Admission and effects remain unconfirmed; do not send a fresh cancellation.`;
    case "not_found":
      return "No saved cancellation result found. This is not proof of no effect. Keep the original request for read-only reconciliation.";
  }
}

export type CancelAttempt = {
  operation: CancelOperation;
  result: CancelResultView | null;
  message: string;
  busy: boolean;
  preAdmissionRefusal: "cancel_observation_stale" | null;
};

export function beginCancelAttempt(operation: CancelOperation, previous: CancelAttempt | null, lookupOnly: boolean): CancelAttempt {
  return {
    operation, result: previous?.result ?? null,
    preAdmissionRefusal: previous?.preAdmissionRefusal ?? null,
    message: lookupOnly ? "Reading saved cancellation outcome…" : "Requesting cancellation admission…",
    busy: true,
  };
}

export function settleCancelAttempt(attempt: CancelAttempt, result: CancelResultView): CancelAttempt {
  // A canonical unknown after failed final recording does not erase an ack
  // already observed in this page. Keep both the receipt and its recording limit.
  if (attempt.result?.recordingFailure && ["accepted", "rejected", "already_stopped"].includes(attempt.result.state)
    && ["unconfirmed", "not_found"].includes(result.state)) {
    return { ...attempt, busy: false,
      message: `${cancelResultMessage(attempt.result)} Latest lookup has no retained admission evidence. ${cancelResultMessage(result)}` };
  }
  const message = attempt.preAdmissionRefusal && result.state === "not_found"
    ? `Original request was refused before admission: ${attempt.preAdmissionRefusal}. ${cancelResultMessage(result)} An explicit new cancellation obtains a fresh fence.`
    : cancelResultMessage(result);
  return { ...attempt, result, message, busy: false };
}

export function failCancelAttempt(attempt: CancelAttempt, error: unknown, lookupOnly: boolean): CancelAttempt {
  let refusal = attempt.preAdmissionRefusal;
  if (!lookupOnly && error instanceof RuntimeControlHttpError && error.receipt.kind === "problem") {
    const details = error.receipt.problem.yoi_failure.details;
    const cause = typeof details === "string" ? details : details.cause;
    const command = typeof details === "string" ? null : details.command;
    if (cause === "cancel_observation_stale" && command == null) refusal = cause;
  }
  return { ...attempt, preAdmissionRefusal: refusal, busy: false, message: refusal
    ? `Cancel was refused before admission because the observation is stale. No command was issued for this request. Keep its evidence; explicitly allow a new cancellation to obtain a fresh fence.${lookupOnly ? ` Latest lookup failed: ${cancelFailureMessage(error)}` : ""}`
    : attempt.result ? `${cancelResultMessage(attempt.result)} Latest lookup failed: ${cancelFailureMessage(error)}`
    : cancelFailureMessage(error) };
}

export function canStartNewCancellation(attempt: CancelAttempt): boolean {
  return !attempt.busy && (attempt.preAdmissionRefusal === "cancel_observation_stale"
    || ["accepted", "already_stopped", "rejected"].includes(attempt.result?.state ?? ""));
}

export function cancelFailureMessage(error: unknown): string {
  if (error instanceof RuntimeControlHttpError) {
    return `${error.message} ${error.notice.details.map((detail) => `${detail.label}: ${detail.value}`).join(". ")} No cancellation admission or termination result was confirmed.`;
  }
  return "Cancellation response could not be observed safely. Admission and effects are unknown; keep the original request and query its outcome, not a new cancellation.";
}
