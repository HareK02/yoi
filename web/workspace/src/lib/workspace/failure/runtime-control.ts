import type { Category, FailureContext } from "#lib/generated/error-contract.ts";
import type {
  CleanupWorkerCandidate,
  RuntimeControlCause,
  RuntimeWorkerLifecycleResult,
} from "#lib/generated/runtime-api.ts";
export type { RuntimeControlCause } from "#lib/generated/runtime-api.ts";
import type {
  RuntimeControlFailure,
  WorkerCommandKind,
  WorkerCommandResult,
  WorkerFlowObservation,
  WorkerState,
  WorkerStateSnapshot,
  WorkerSubmissionAck,
} from "#lib/generated/protocol.ts";
import type { ApiResult } from "#lib/workspace/api/http.ts";
import { readBoundedJson } from "#lib/workspace/api/http.ts";
import { failureNotice } from "./model.ts";
import { failureRecord, failureString, receiveProblem } from "./receive.ts";
import type { DetailsDecoder, FailureReceipt } from "./receive.ts";

// protocol::control_failureの公開enum。共通envelope/Problem検証はreceiveが所有する。
const CAUSES = {
  runtime_missing: "dependency",
  worker_missing: "dependency",
  invalid_worker_identifier: "invalid_input",
  runtime_stopped: "dependency",
  execution_unavailable: "dependency",
  execution_failed: "internal",
  execution_rejected: "conflict",
  command_invalid_state: "conflict",
  command_id_stale: "conflict",
  command_conflict: "conflict",
  command_acknowledgement_timed_out: "unknown",
  command_send_failed: "unknown",
  cancel_observation_stale: "conflict",
  cancel_request_conflict: "conflict",
  cancel_result_capacity: "conflict",
  command_controller_closed: "dependency",
  command_subject_release_reserved: "conflict",
  command_id_exhausted: "conflict",
  restore_observation_stale: "conflict",
  restore_observation_conflict: "conflict",
  restore_admission_busy: "conflict",
  stop_observation_conflict: "conflict",
  stop_request_conflict: "conflict",
  stop_admission_busy: "conflict",
  stop_request_interrupted: "conflict",
  stop_terminated_persistence_failed: "internal",
  stop_terminated_persistence_outcome_unknown: "unknown",
  stop_terminated_cleanup_failed: "dependency",
  create_request_conflict: "conflict",
  spawn_workdir_missing: "invalid_input",
  self_removal_forbidden: "conflict",
  removal_held: "conflict",
  removal_ticket_claim_pending: "conflict",
  removal_blocked: "conflict",
  removal_managed_workdir_conflict: "conflict",
  removal_store_unavailable: "dependency",
  worker_not_stopped: "conflict",
  invalid_request: "invalid_input",
  workspace_binding_mismatch: "authorization",
  configuration_unavailable: "dependency",
  working_directory_failed: "dependency",
  persistence_failed: "internal",
  persistence_outcome_unknown: "unknown",
  store_unavailable: "internal",
  recording_source_unavailable: "dependency",
  recording_ownership_unknown: "unknown",
  recording_execution_unconfirmed: "unknown",
  state_unavailable: "internal",
  authorization_failed: "authorization",
  connection_failed: "dependency",
  transport_failed: "unknown",
  timed_out: "unknown",
  request_encoding_failed: "invalid_input",
  client_setup_failed: "internal",
  response_too_large: "dependency",
  invalid_response: "dependency",
  result_unavailable: "unknown",
  unsupported_operation: "invalid_input",
  remote_rejected: "dependency",
} as const satisfies Record<RuntimeControlCause, Category>;
const causes: ReadonlySet<string> = new Set(Object.keys(CAUSES));

export function runtimeControlCategory(cause: RuntimeControlCause): Category {
  return CAUSES[cause];
}

function invalidCommand(): never {
  throw new Error("Runtime command evidence could not be interpreted safely.");
}

function commandRecord(
  value: unknown,
  required: readonly string[],
  optional: readonly string[] = [],
): Record<string, unknown> {
  const item = failureRecord(value);
  const allowed = new Set([...required, ...optional]);
  if (
    required.some((key) => !Object.hasOwn(item, key)) ||
    Object.keys(item).some((key) => !allowed.has(key))
  ) return invalidCommand();
  return item;
}

function commandEnum<T extends string>(value: unknown, values: readonly T[]): T {
  if (typeof value !== "string" || !values.includes(value as T)) {
    return invalidCommand();
  }
  return value as T;
}

function commandInteger(value: unknown): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    return invalidCommand();
  }
  return value;
}

function commandState(value: unknown): WorkerState {
  const item = failureRecord(value);
  if (item.kind === "idle") {
    commandRecord(item, ["kind"]);
    return { kind: "idle" };
  }
  if (item.kind !== "busy") return invalidCommand();
  commandRecord(item, ["kind", "state"]);
  const busy = commandRecord(item.state, ["kind", "state"]);
  if (busy.kind === "run") {
    return {
      kind: "busy",
      state: {
        kind: "run",
        state: commandEnum(busy.state, ["running", "pausing", "paused", "cancelling"]),
      },
    };
  }
  if (busy.kind !== "maintenance" || busy.state !== "compacting") {
    return invalidCommand();
  }
  return { kind: "busy", state: { kind: "maintenance", state: "compacting" } };
}

function commandFlow(value: unknown): WorkerFlowObservation {
  if (value === undefined) return { kind: "unavailable" };
  const item = failureRecord(value);
  if (item.kind === "none" || item.kind === "unavailable") {
    commandRecord(item, ["kind"]);
    return { kind: item.kind };
  }
  if (item.kind !== "observed") return invalidCommand();
  commandRecord(item, ["kind", "flow"]);
  const flow = commandRecord(item.flow, [
    "instance_id", "definition_id", "definition_digest", "definition_name",
    "current_state", "current_state_terminal", "status",
  ]);
  if (typeof flow.current_state_terminal !== "boolean") return invalidCommand();
  return {
    kind: "observed",
    flow: {
      instance_id: failureString(flow.instance_id, 4096),
      definition_id: failureString(flow.definition_id, 4096),
      definition_digest: failureString(flow.definition_digest, 4096),
      definition_name: failureString(flow.definition_name, 4096),
      current_state: failureString(flow.current_state, 4096),
      current_state_terminal: flow.current_state_terminal,
      status: commandEnum(flow.status, ["active", "completed", "cancelled"]),
    },
  };
}

function commandSnapshot(value: unknown): WorkerStateSnapshot {
  const item = commandRecord(value, ["state_sequence", "last_command_id", "state"], [
    "last_finished_submission_request_id", "flow",
  ]);
  return {
    state_sequence: commandInteger(item.state_sequence),
    last_command_id: commandInteger(item.last_command_id),
    ...(item.last_finished_submission_request_id === undefined ? {} : {
      last_finished_submission_request_id: item.last_finished_submission_request_id === null
        ? null
        : failureString(item.last_finished_submission_request_id, 4096),
    }),
    state: commandState(item.state),
    flow: commandFlow(item.flow),
  };
}

// admission観測のみを保持する。Run完了や現在state、原因をcommandから導出しない。
export function parseWorkerCommandResult(value: unknown): WorkerCommandResult {
  const item = failureRecord(value);
  const kind = item.kind;
  if (kind === "acknowledged") {
    commandRecord(item, ["kind", "acknowledgement"]);
    const ack = commandRecord(item.acknowledgement, [
      "command_id", "command", "disposition", "state",
    ]);
    return {
      kind,
      acknowledgement: {
        command_id: commandInteger(ack.command_id),
        command: commandKind(ack.command),
        disposition: commandEnum(ack.disposition, [
          "accepted", "stale_command_id", "conflict", "invalid_state",
        ]),
        state: commandSnapshot(ack.state),
      },
    };
  }
  if (kind !== "unconfirmed" && kind !== "not_delivered") return invalidCommand();
  commandRecord(item, kind === "unconfirmed"
    ? ["kind", "command", "delivery", "reason"]
    : ["kind", "command"], ["command_id"]);
  const command = commandKind(item.command);
  const command_id = item.command_id == null ? null : commandInteger(item.command_id);
  return kind === "not_delivered"
    ? { kind, command, command_id }
    : {
      kind, command, command_id,
      delivery: commandEnum(item.delivery, ["enqueued", "unknown"]),
      reason: commandEnum(item.reason, ["timed_out", "lagged", "closed", "send_failed"]),
    };
}

function commandKind(value: unknown): WorkerCommandKind {
  return commandEnum(value, ["resume", "cancel", "pause", "compact", "shutdown"]);
}

export type RuntimeCommandEvidence = Pick<RuntimeWorkerLifecycleResult, "command"> & {
  commandEvidenceUnavailable?: true;
};

export function parseRuntimeCommand(value: unknown): RuntimeCommandEvidence {
  if (value === undefined) return {};
  if (value === null) return { command: null };
  try {
    return { command: parseWorkerCommandResult(value) };
  } catch {
    // 任意evidenceの破損で、別の正本が持つlifecycle stateやcauseを失わない。
    return { commandEvidenceUnavailable: true };
  }
}

export type RuntimeControlEvidence =
  & Pick<RuntimeWorkerLifecycleResult, "control" | "control_explanation">
  & {
    controlUnsupported?: boolean;
  };

export function parseRuntimeControl(
  value: unknown,
  explanation?: unknown,
): RuntimeControlEvidence {
  const cause: RuntimeControlEvidence = value === undefined
    ? {}
    : value === null
    ? { control: null }
    : typeof value === "string" && causes.has(value)
    ? { control: value as RuntimeControlCause }
    : { controlUnsupported: true };
  if (explanation === undefined || explanation === null) {
    return {
      ...cause,
      ...(explanation === null ? { control_explanation: null } : {}),
    };
  }
  try {
    const text = failureString(explanation);
    return text.trim() ? { ...cause, control_explanation: text } : cause;
  } catch {
    // 説明の欠落・不正で、別の正本が持つ操作stateやcauseを上書きしない。
    return cause;
  }
}

// 操作stateやdiagnosticsから主原因を推測せず、ownerが組にした公開説明だけを使う。
export function runtimeControlMessage(
  result: RuntimeControlEvidence,
  fallback: string,
): string {
  if (result.controlUnsupported) {
    return `${fallback}. The Runtime returned an unsupported control cause.`;
  }
  if (!result.control) {
    return `${fallback}. No supported Runtime control cause was provided.`;
  }
  return result.control_explanation ??
    `${fallback}. The Runtime control explanation is unavailable.`;
}

function submissionAck(value: unknown): WorkerSubmissionAck {
  const item = commandRecord(value, [
    "submission_request_id", "submission_id", "disposition", "outcome",
  ]);
  // Opaque saved IDs may contain controls. Keep their bytes; never promote them
  // to display prose or normalize them into a different request identity.
  const identity = (value: unknown): string => {
    if (typeof value !== "string" || value.length === 0 || new TextEncoder().encode(value).length > 512) {
      return invalidCommand();
    }
    return value;
  };
  const outcome = failureRecord(item.outcome);
  const stage = commandEnum(outcome.stage, [
    "accepted", "input_committed", "failed_before_commit",
  ]);
  commandRecord(outcome, stage === "failed_before_commit" ? ["stage", "reason"] : ["stage"]);
  return {
    submission_request_id: identity(item.submission_request_id),
    submission_id: identity(item.submission_id),
    disposition: commandEnum(item.disposition, ["started", "queued"]),
    outcome: stage === "failed_before_commit" ? {
      stage,
      reason: commandEnum(outcome.reason, [
        "active_flow", "flow_resolution", "input_validation", "input_preparation", "persistence",
      ]),
    } : { stage },
  };
}

export type RuntimeControlDetails = RuntimeControlCause | RuntimeControlFailure;

const uuidV7 = /^[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

function validRemovalAttempt(context: FailureContext, raw: unknown): boolean {
  const { operations, correlation, causes, diagnostics, supplementary_omitted } = context;
  if (
    operations.length !== 2 || causes.length || diagnostics.length || supplementary_omitted ||
    (correlation !== null && !uuidV7.test(correlation))
  ) return false;
  const [removal, target] = operations;
  try {
    const wire = commandRecord(raw, [
      "operations", "correlation", "causes", "diagnostics", "supplementary_omitted",
    ]);
    if (!Array.isArray(wire.operations)) return false;
    for (const op of wire.operations) commandRecord(op, ["operation", "stage", "operation_ref"]);
  } catch {
    return false;
  }
  return removal.operation === "worker_remove" &&
    ["prepare", "detach", "metadata_commit"].includes(removal.stage) &&
    /^wro_[0-9a-f]{32}$/.test(removal.operation_ref ?? "") &&
    target.operation === "worker_target" && target.stage === "identified" &&
    uuidV7.test(target.operation_ref ?? "");
}

export const decodeRuntimeControl: DetailsDecoder<RuntimeControlDetails> = (
  failure,
  wire,
) => {
  if (
    failure.domain !== "runtime_control" || failure.details_version !== 1 ||
    !causes.has(failure.reason)
  ) {
    return { kind: "unsupported" };
  }
  if (failure.category !== CAUSES[failure.reason as RuntimeControlCause]) {
    return { kind: "invalid" };
  }
  if (failure.reason === "removal_managed_workdir_conflict") {
    if (
      failure.details !== failure.reason || (wire?.status !== undefined && wire.status !== 409) ||
      !validRemovalAttempt(failure.context, wire?.context ?? failure.context)
    ) return { kind: "invalid" };
  }
  if (failure.reason === "removal_store_unavailable") {
    if (
      failure.details !== failure.reason || (wire?.status !== undefined && wire.status !== 503) ||
      (failure.context.operations.length !== 0 && (
        !validRemovalAttempt(failure.context, wire?.context ?? failure.context) ||
        !failure.context.correlation || failure.context.operations[0].stage !== "detach"
      ))
    ) return { kind: "invalid" };
  }
  if (typeof failure.details === "string") {
    return failure.details === failure.reason
      ? { kind: "known", details: failure.details as RuntimeControlCause }
      : { kind: "invalid" };
  }
  try {
    const details = commandRecord(failure.details, ["cause"], ["command", "submission"]);
    if (details.cause !== failure.reason) return { kind: "invalid" };
    return {
      kind: "known",
      details: {
        cause: details.cause as RuntimeControlCause,
        ...(details.command === undefined ? {} : {
          command: details.command === null ? null : parseWorkerCommandResult(details.command),
        }),
        ...(details.submission === undefined ? {} : {
          submission: details.submission === null ? null : submissionAck(details.submission),
        }),
      },
    };
  } catch {
    return { kind: "invalid" };
  }
};

export class RuntimeControlHttpError extends Error {
  readonly notice;
  constructor(
    readonly status: number,
    readonly receipt: FailureReceipt<RuntimeControlDetails>,
  ) {
    const notice = failureNotice(receipt);
    super(notice.explanation);
    this.name = "RuntimeControlHttpError";
    this.notice = notice;
  }
}

export async function runtimeControlHttpError(
  response: Response,
  candidate?: Pick<CleanupWorkerCandidate, "runtime_worker_id" | "removal_operation_id">,
): Promise<RuntimeControlHttpError> {
  const receipt = await receiveProblem(response, decodeRuntimeControl);
  if (candidate && receipt.kind === "problem" &&
    (receipt.problem.yoi_failure.reason === "removal_managed_workdir_conflict" ||
      (receipt.problem.yoi_failure.reason === "removal_store_unavailable" &&
        receipt.problem.yoi_failure.context.operations.length > 0))) {
    const [removal, target] = receipt.problem.yoi_failure.context.operations;
    if (
      target.operation_ref !== candidate.runtime_worker_id ||
      (candidate.removal_operation_id != null && removal.operation_ref !== candidate.removal_operation_id)
    ) return new RuntimeControlHttpError(response.status, { kind: "invalid" });
  }
  return new RuntimeControlHttpError(response.status, receipt);
}

export async function runtimeControlJson<T>(
  response: Response,
  parse: (value: unknown) => T,
): Promise<T> {
  if (!response.ok) throw await runtimeControlHttpError(response);
  return parse(await readBoundedJson(response, 8 * 1024 * 1024));
}

// RuntimeのGETにも同じ受信境界を使う。http.tsの汎用legacy表示へraw bodyを渡さない。
export async function loadRuntimeJson<T>(
  fetchFn: typeof fetch,
  path: string,
  init: RequestInit | undefined,
  parse: (value: unknown) => T,
): Promise<ApiResult<T>> {
  try {
    return {
      data: await runtimeControlJson(await fetchFn(path, init), parse),
      error: null,
    };
  } catch (error) {
    return {
      data: null,
      error: error instanceof RuntimeControlHttpError
        ? error.message
        : "Runtime response could not be loaded safely.",
      ...(error instanceof RuntimeControlHttpError
        ? { status: error.status }
        : {}),
    };
  }
}
