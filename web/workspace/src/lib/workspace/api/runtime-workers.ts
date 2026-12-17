import type {
  CleanupTargetKind,
  CleanupWorkdirCandidate,
  CleanupWorkdirCleanliness,
  CleanupWorkdirFileStatus,
  CleanupWorkerCandidate,
  Diagnostic,
  RuntimeCleanupExecutionResponse,
  RuntimeCleanupExecutionResult,
  RuntimeCleanupPlanResponse,
  RuntimeWorkerLifecycleResult,
  WorkerOperationState,
  WorkerRestoreResponse,
  WorkerRestoreState,
  WorkerRetentionResponse,
} from "#lib/generated/runtime-api.ts";

import type { DomainFailureDetails } from "#lib/generated/domain-failures.ts";
import { decodeDomainFailureDetails } from "#lib/workspace/failure/domains.ts";
import type {
  StartupCleanup,
  StartupCleanupFailure,
  StartupFailureAttachment,
  StartupFailurePhase,
  StartupIoKind,
  StartupPersistenceOutcome,
  StartupResourceFacts,
  StartupResources,
  StartupSecondaryFailure,
} from "#lib/generated/protocol.ts";
import { FAILURE_LIMITS } from "#lib/generated/error-contract.ts";
import { decodeFailure, decodeProblem, failureString, parseUnambiguousJson } from "#lib/workspace/failure/receive.ts";
import {
  decodeRuntimeControl,
  parseRuntimeCommand,
  parseRuntimeControl,
} from "#lib/workspace/failure/runtime-control.ts";
import type {
  RuntimeCommandEvidence,
  RuntimeControlEvidence,
} from "#lib/workspace/failure/runtime-control.ts";
import {
  parseWorkerRemovalObservation,
  parseWorkerSummary,
} from "#lib/workspace/api/workers.ts";

export type WorkdirCleanupReceipt = ReturnType<
  typeof decodeFailure<DomainFailureDetails>
>;
export type ParsedRuntimeWorkerLifecycleResult =
  & Omit<RuntimeWorkerLifecycleResult, "cleanup_failures">
  & RuntimeControlEvidence
  & RuntimeCommandEvidence
  & { cleanup_failures: WorkdirCleanupReceipt[] };

const MAX_STRING_BYTES = 4_096;
const MAX_CANDIDATES = 1_000;
const MAX_RESULTS = 2_000;
const MAX_DIAGNOSTICS = 64;
const encoder = new TextEncoder();
type JsonObject = Record<string, unknown>;

const TARGET_KINDS = new Set<CleanupTargetKind>([
  "worker_delete",
  "workdir_clean_cleanup",
  "workdir_dirty_discard",
  "workdir_record_delete",
]);
const FILE_STATUSES = new Set<CleanupWorkdirFileStatus>([
  "pending",
  "present",
  "active",
  "cleanup_pending",
  "not_found",
  "corrupted",
  "failed",
  "unknown",
]);
const CLEANLINESS = new Set<CleanupWorkdirCleanliness>([
  "clean",
  "dirty",
  "unknown",
]);

export class RuntimeWorkerValidationError extends Error {
  constructor(message: string) {
    super(message.slice(0, 256));
    this.name = "RuntimeWorkerValidationError";
  }
}

function fail(path: string, message: string): never {
  throw new RuntimeWorkerValidationError(`${path} ${message}`);
}

function object(value: unknown, path: string): JsonObject {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return fail(path, "must be an object");
  }
  return value as JsonObject;
}

function exactKeys(
  value: JsonObject,
  required: readonly string[],
  optional: readonly string[],
  path: string,
): void {
  const allowed = new Set([...required, ...optional]);
  for (const key of Object.keys(value)) {
    if (!allowed.has(key)) {
      fail(`${path}.${key}`, "is not part of the wire contract");
    }
  }
  for (const key of required) {
    if (!Object.hasOwn(value, key)) fail(`${path}.${key}`, "is required");
  }
}

function boundedString(
  value: unknown,
  path: string,
  allowEmpty = false,
): string {
  if (typeof value !== "string") return fail(path, "must be a string");
  if (!allowEmpty && value.length === 0) return fail(path, "must not be empty");
  if (encoder.encode(value).byteLength > MAX_STRING_BYTES) {
    return fail(path, `must be at most ${MAX_STRING_BYTES} UTF-8 bytes`);
  }
  return value;
}

function boolean(value: unknown, path: string): boolean {
  if (typeof value !== "boolean") return fail(path, "must be a boolean");
  return value;
}

function array(value: unknown, path: string, max: number): unknown[] {
  if (!Array.isArray(value)) return fail(path, "must be an array");
  if (value.length > max) {
    return fail(path, `must contain at most ${max} items`);
  }
  return value;
}

function strings(value: unknown, path: string): string[] {
  return array(value, path, MAX_CANDIDATES).map((entry, index) =>
    boundedString(entry, `${path}[${index}]`)
  );
}

function optionalNullableString(
  value: unknown,
  path: string,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return boundedString(value, path);
}

function optionalNullableSafeInteger(
  value: unknown,
  path: string,
): number | null | undefined {
  if (value === undefined || value === null) return value;
  if (!Number.isSafeInteger(value) || (value as number) < 0) {
    return fail(path, "must be a non-negative safe integer");
  }
  return value as number;
}

function targetKind(value: unknown, path: string): CleanupTargetKind {
  if (
    typeof value !== "string" || !TARGET_KINDS.has(value as CleanupTargetKind)
  ) {
    return fail(path, "has an unknown cleanup action");
  }
  return value as CleanupTargetKind;
}

function diagnostic(value: unknown, path: string): Diagnostic {
  const item = object(value, path);
  exactKeys(item, ["code", "severity", "message"], [], path);
  const severity = boundedString(item.severity, `${path}.severity`);
  if (severity !== "info" && severity !== "warning" && severity !== "error") {
    fail(`${path}.severity`, "has an unknown value");
  }
  return {
    code: boundedString(item.code, `${path}.code`),
    severity,
    message: boundedString(item.message, `${path}.message`, true),
  };
}

function diagnostics(value: unknown, path: string): Diagnostic[] {
  return array(value, path, MAX_DIAGNOSTICS).map((entry, index) =>
    diagnostic(entry, `${path}[${index}]`)
  );
}

function workerCandidate(value: unknown, path: string): CleanupWorkerCandidate {
  const item = object(value, path);
  exactKeys(
    item,
    [
      "target_id",
      "action",
      "worker_id",
      "runtime_worker_id",
      "runtime_id",
      "reason",
      "pinned",
      "retention_state",
      "linked_workdir_ids",
      "running_linked",
      "removal_operation_id",
    ],
    ["blocking_reason", "estimated_reclaim_bytes"],
    path,
  );
  return {
    target_id: boundedString(item.target_id, `${path}.target_id`),
    action: targetKind(item.action, `${path}.action`),
    worker_id: boundedString(item.worker_id, `${path}.worker_id`),
    runtime_worker_id: boundedString(
      item.runtime_worker_id,
      `${path}.runtime_worker_id`,
    ),
    runtime_id: boundedString(item.runtime_id, `${path}.runtime_id`),
    reason: boundedString(item.reason, `${path}.reason`, true),
    blocking_reason: optionalNullableString(
      item.blocking_reason,
      `${path}.blocking_reason`,
    ),
    pinned: boolean(item.pinned, `${path}.pinned`),
    retention_state: boundedString(
      item.retention_state,
      `${path}.retention_state`,
    ),
    linked_workdir_ids: strings(
      item.linked_workdir_ids,
      `${path}.linked_workdir_ids`,
    ),
    running_linked: boolean(item.running_linked, `${path}.running_linked`),
    removal_operation_id: item.removal_operation_id === null
      ? null
      : boundedString(item.removal_operation_id, `${path}.removal_operation_id`),
    estimated_reclaim_bytes: optionalNullableSafeInteger(
      item.estimated_reclaim_bytes,
      `${path}.estimated_reclaim_bytes`,
    ),
  };
}

function workdirCandidate(
  value: unknown,
  path: string,
): CleanupWorkdirCandidate {
  const item = object(value, path);
  exactKeys(
    item,
    [
      "target_id",
      "action",
      "workdir_id",
      "runtime_id",
      "repository_key",
      "reason",
      "linked_worker_ids",
      "linked_running_worker_ids",
      "running_linked",
      "pinned_linked",
      "file_status",
      "cleanliness",
    ],
    ["blocking_reason", "estimated_reclaim_bytes"],
    path,
  );
  const fileStatus = boundedString(item.file_status, `${path}.file_status`);
  const cleanliness = boundedString(item.cleanliness, `${path}.cleanliness`);
  if (!FILE_STATUSES.has(fileStatus as CleanupWorkdirFileStatus)) {
    fail(`${path}.file_status`, "has an unknown value");
  }
  if (!CLEANLINESS.has(cleanliness as CleanupWorkdirCleanliness)) {
    fail(`${path}.cleanliness`, "has an unknown value");
  }
  return {
    target_id: boundedString(item.target_id, `${path}.target_id`),
    action: targetKind(item.action, `${path}.action`),
    workdir_id: boundedString(item.workdir_id, `${path}.workdir_id`),
    runtime_id: boundedString(item.runtime_id, `${path}.runtime_id`),
    repository_key: boundedString(
      item.repository_key,
      `${path}.repository_key`,
    ),
    reason: boundedString(item.reason, `${path}.reason`, true),
    blocking_reason: optionalNullableString(
      item.blocking_reason,
      `${path}.blocking_reason`,
    ),
    linked_worker_ids: strings(
      item.linked_worker_ids,
      `${path}.linked_worker_ids`,
    ),
    linked_running_worker_ids: strings(
      item.linked_running_worker_ids,
      `${path}.linked_running_worker_ids`,
    ),
    running_linked: boolean(item.running_linked, `${path}.running_linked`),
    pinned_linked: boolean(item.pinned_linked, `${path}.pinned_linked`),
    file_status: fileStatus as CleanupWorkdirFileStatus,
    cleanliness: cleanliness as CleanupWorkdirCleanliness,
    estimated_reclaim_bytes: optionalNullableSafeInteger(
      item.estimated_reclaim_bytes,
      `${path}.estimated_reclaim_bytes`,
    ),
  };
}

export function parseWorkerRetentionResponse(
  value: unknown,
): WorkerRetentionResponse {
  const item = object(value, "Worker retention response");
  exactKeys(
    item,
    ["workspace_id", "runtime_id", "worker_id", "pinned", "retention_state"],
    [],
    "Worker retention response",
  );
  return {
    workspace_id: boundedString(
      item.workspace_id,
      "Worker retention response.workspace_id",
    ),
    runtime_id: boundedString(
      item.runtime_id,
      "Worker retention response.runtime_id",
    ),
    worker_id: boundedString(
      item.worker_id,
      "Worker retention response.worker_id",
    ),
    pinned: boolean(item.pinned, "Worker retention response.pinned"),
    retention_state: boundedString(
      item.retention_state,
      "Worker retention response.retention_state",
    ),
  };
}

const WORKER_OPERATION_STATES = new Set<WorkerOperationState>([
  "accepted",
  "unsupported",
  "rejected",
]);

export function parseRuntimeWorkerLifecycleResult(
  value: unknown,
): ParsedRuntimeWorkerLifecycleResult {
  const item = object(value, "Runtime Worker lifecycle result");
  exactKeys(
    item,
    ["state", "runtime_id", "worker_id", "diagnostics"],
    ["replayed", "cleanup_failures", "control", "control_explanation", "command"],
    "Runtime Worker lifecycle result",
  );
  const state = boundedString(
    item.state,
    "Runtime Worker lifecycle result.state",
  );
  if (!WORKER_OPERATION_STATES.has(state as WorkerOperationState)) {
    fail("Runtime Worker lifecycle result.state", "has an unknown value");
  }
  // Unreadable optional evidence must not overwrite the authoritative Stop result.
  const cleanup = item.cleanup_failures;
  const cleanup_failures: WorkdirCleanupReceipt[] = cleanup === undefined
    ? []
    : !Array.isArray(cleanup)
    ? [{ kind: "invalid" }]
    : cleanup.length > MAX_DIAGNOSTICS
    ? [{ kind: "too_large" }]
    : cleanup.map((attachment): WorkdirCleanupReceipt => {
      if (typeof attachment !== "string") return { kind: "invalid" };
      const decoded = decodeFailure(attachment, decodeDomainFailureDetails);
      return decoded.kind === "known" && decoded.failure.domain !== "workdir"
        ? { kind: "unsupported" }
        : decoded;
    });
  return {
    cleanup_failures,
    ...parseRuntimeControl(item.control, item.control_explanation),
    ...parseRuntimeCommand(item.command),
    replayed: item.replayed === undefined
      ? false
      : boolean(item.replayed, "Runtime Worker lifecycle result.replayed"),
    state: state as WorkerOperationState,
    runtime_id: boundedString(
      item.runtime_id,
      "Runtime Worker lifecycle result.runtime_id",
    ),
    worker_id: boundedString(
      item.worker_id,
      "Runtime Worker lifecycle result.worker_id",
    ),
    diagnostics: diagnostics(
      item.diagnostics,
      "Runtime Worker lifecycle result.diagnostics",
    ),
  };
}

// 観測の保持だけを行う。attachmentのdecode・公開説明・settlementの選択はしない。
export type RestoreStartupEvidence = {
  primary: StartupFailureAttachment;
  secondary: StartupSecondaryFailure[];
  resources: StartupResourceFacts | null;
  persistence: StartupPersistenceOutcome | null;
  io_kind: StartupIoKind | null;
};
type RestoreStartupReceipt = {
  startup?: RestoreStartupEvidence | null;
  startupEvidenceUnavailable?: true;
};

const STARTUP_PHASES = {
  cleanup: true,
  runtime_record_delete: true,
  runtime_snapshot_save: true,
  runtime_removal_publish: true,
  runtime_reconciliation_record_save: true,
  runtime_reconciliation_publish: true,
  metadata_save: true,
} as const satisfies Record<StartupFailurePhase, true>;
const STARTUP_CLEANUP_FAILURES = {
  ownership: true,
  workdir: true,
  artifacts: true,
  allocation: true,
  feature: true,
  unsupported: true,
} as const satisfies Record<StartupCleanupFailure, true>;
const STARTUP_PERSISTENCE = {
  persisted: true,
  not_saved: true,
  conflict: true,
  outcome_unknown: true,
} as const satisfies Record<StartupPersistenceOutcome, true>;
const STARTUP_RESOURCES = {
  none: true,
  worker_startup: true,
  unproven: true,
} as const satisfies Record<StartupResources, true>;
const STARTUP_CLEANUP = {
  not_needed: true,
  required: true,
  confirmed: true,
} as const satisfies Record<Extract<StartupCleanup, string>, true>;
const STARTUP_IO = {
  not_found: true,
  permission_denied: true,
  already_exists: true,
  invalid_input: true,
  invalid_data: true,
  interrupted: true,
  timed_out: true,
  would_block: true,
  unexpected_eof: true,
  other: true,
} as const satisfies Record<StartupIoKind, true>;

function startupEnum<T extends string>(
  value: unknown,
  values: Record<T, true>,
  path: string,
): T {
  if (typeof value !== "string" || !Object.hasOwn(values, value)) {
    return fail(path, "has an unsupported value");
  }
  return value as T;
}

function startupCleanup(value: unknown, path: string): StartupCleanup {
  if (typeof value === "string") {
    return startupEnum(value, STARTUP_CLEANUP, path);
  }
  const item = object(value, path);
  exactKeys(item, ["failed"], [], path);
  return {
    failed: startupEnum(
      item.failed,
      STARTUP_CLEANUP_FAILURES,
      `${path}.failed`,
    ),
  };
}

function startupResources(value: unknown, path: string): StartupResourceFacts {
  const item = object(value, path);
  exactKeys(
    item,
    ["resources", "cleanup", "durable_effects_possible"],
    [],
    path,
  );
  return {
    resources: startupEnum(
      item.resources,
      STARTUP_RESOURCES,
      `${path}.resources`,
    ),
    cleanup: startupCleanup(item.cleanup, `${path}.cleanup`),
    durable_effects_possible: boolean(
      item.durable_effects_possible,
      `${path}.durable_effects_possible`,
    ),
  };
}

function startupSecondary(
  value: unknown,
  path: string,
): StartupSecondaryFailure {
  const item = object(value, path);
  switch (item.kind) {
    case "projection_unavailable":
      exactKeys(item, ["kind", "phase"], [], path);
      return {
        kind: item.kind,
        phase: startupEnum(item.phase, STARTUP_PHASES, `${path}.phase`),
      };
    case "cleanup":
      exactKeys(item, ["kind", "failure"], [], path);
      return {
        kind: item.kind,
        failure: startupEnum(
          item.failure,
          STARTUP_CLEANUP_FAILURES,
          `${path}.failure`,
        ),
      };
    case "persistence":
      exactKeys(item, ["kind", "phase", "outcome"], [], path);
      return {
        kind: item.kind,
        phase: startupEnum(item.phase, STARTUP_PHASES, `${path}.phase`),
        outcome: startupEnum(
          item.outcome,
          STARTUP_PERSISTENCE,
          `${path}.outcome`,
        ),
      };
    default:
      return fail(`${path}.kind`, "has an unsupported value");
  }
}

function restoreStartup(value: unknown, path: string): RestoreStartupReceipt {
  if (value === undefined) return {};
  if (value === null) return { startup: null };
  try {
    const item = object(value, path);
    exactKeys(item, ["primary"], [
      "secondary",
      "resources",
      "persistence",
      "io_kind",
    ], path);
    return {
      startup: {
        // Serdeのtransparent stringはopaqueなまま保持する。JSON本文を表示に使わない。
        primary: failureString(item.primary, FAILURE_LIMITS.bytes),
        secondary: item.secondary === undefined
          ? []
          : array(item.secondary, `${path}.secondary`, MAX_DIAGNOSTICS).map(
            (entry, index) =>
              startupSecondary(entry, `${path}.secondary[${index}]`),
          ),
        resources: item.resources == null
          ? null
          : startupResources(item.resources, `${path}.resources`),
        persistence: item.persistence == null ? null : startupEnum(
          item.persistence,
          STARTUP_PERSISTENCE,
          `${path}.persistence`,
        ),
        io_kind: item.io_kind == null
          ? null
          : startupEnum(item.io_kind, STARTUP_IO, `${path}.io_kind`),
      },
    };
  } catch {
    // 未対応・不正な任意観測で、別の正本が持つRestore stateを失わない。
    return { startupEvidenceUnavailable: true };
  }
}

/** Restore is a wrapped Workspace response, not the flat Stop lifecycle result. */
export function parseWorkerRestoreResponse(
  value: unknown,
): WorkerRestoreResponse & {
  result:
    & WorkerRestoreResponse["result"]
    & RuntimeControlEvidence
    & RestoreStartupReceipt;
} {
  const path = "Worker Restore response";
  const item = object(value, path);
  exactKeys(
    item,
    ["workspace_id", "runtime_id", "worker_id", "result"],
    [],
    path,
  );
  const result = object(item.result, `${path}.result`);
  exactKeys(
    result,
    ["state"],
    ["diagnostics", "worker", "control", "control_explanation", "startup"],
    `${path}.result`,
  );
  const state = boundedString(result.state, `${path}.result.state`);
  if (
    ![
      "accepted",
      "rejected",
      "rolled_back",
      "superseded",
      "reconciliation_required",
    ].includes(state)
  ) {
    fail(`${path}.result.state`, "has an unknown value");
  }
  const workspace_id = boundedString(item.workspace_id, `${path}.workspace_id`);
  const runtime_id = boundedString(item.runtime_id, `${path}.runtime_id`);
  const worker_id = boundedString(item.worker_id, `${path}.worker_id`);
  const worker = result.worker == null
    ? result.worker as null | undefined
    : parseWorkerSummary(result.worker);
  if (
    worker &&
    (worker.runtime_id !== runtime_id || worker.worker_id !== worker_id ||
      (worker.workspace.workspace_id != null &&
        worker.workspace.workspace_id !== workspace_id))
  ) {
    fail(`${path}.result.worker`, "does not match the response identity");
  }
  return {
    workspace_id,
    runtime_id,
    worker_id,
    result: {
      ...parseRuntimeControl(result.control, result.control_explanation),
      ...restoreStartup(result.startup, `${path}.result.startup`),
      state: state as WorkerRestoreState,
      diagnostics: result.diagnostics === undefined
        ? []
        : diagnostics(result.diagnostics, `${path}.result.diagnostics`),
      worker,
    },
  };
}

export function parseRuntimeCleanupPlan(
  value: unknown,
): RuntimeCleanupPlanResponse {
  const item = object(value, "Runtime cleanup plan");
  exactKeys(
    item,
    [
      "workspace_id",
      "runtime_id",
      "generated_at",
      "digest",
      "workers",
      "workdirs",
      "diagnostics",
    ],
    [],
    "Runtime cleanup plan",
  );
  return {
    workspace_id: boundedString(
      item.workspace_id,
      "Runtime cleanup plan.workspace_id",
    ),
    runtime_id: boundedString(
      item.runtime_id,
      "Runtime cleanup plan.runtime_id",
    ),
    generated_at: boundedString(
      item.generated_at,
      "Runtime cleanup plan.generated_at",
    ),
    digest: boundedString(item.digest, "Runtime cleanup plan.digest"),
    workers: array(item.workers, "Runtime cleanup plan.workers", MAX_CANDIDATES)
      .map(
        (entry, index) => workerCandidate(entry, `Runtime cleanup plan.workers[${index}]`),
      ),
    workdirs: array(
      item.workdirs,
      "Runtime cleanup plan.workdirs",
      MAX_CANDIDATES,
    ).map(
      (entry, index) => workdirCandidate(entry, `Runtime cleanup plan.workdirs[${index}]`),
    ),
    diagnostics: diagnostics(
      item.diagnostics,
      "Runtime cleanup plan.diagnostics",
    ),
  };
}

function executionResult(
  value: unknown,
  path: string,
): RuntimeCleanupExecutionResult {
  const item = object(value, path);
  exactKeys(
    item,
    ["target_id", "status", "message"],
    ["action", "removal"],
    path,
  );
  return {
    target_id: boundedString(item.target_id, `${path}.target_id`),
    action: item.action === undefined ? undefined : targetKind(item.action, `${path}.action`),
    status: boundedString(item.status, `${path}.status`),
    message: boundedString(item.message, `${path}.message`, true),
    removal: item.removal == null
      ? item.removal as null | undefined
      : parseWorkerRemovalObservation(item.removal, `${path}.removal`),
  };
}

// The single-target 400 wrapper covers failures both before and after
// dispatch. Only the nested, bounded owner response can distinguish them.
function removalRefusal(message: string): string | undefined {
  const path = "Worker removal refusal";
  const inner = object(parseUnambiguousJson(message), path);
  if ("code" in inner) {
    exactKeys(inner, ["code", "message"], [], path);
    if (typeof inner.message !== "string") return;
    switch (inner.code) {
      case "retention_inventory_unavailable":
        return "Retention inventory could not be loaded.";
      case "worker_removal_conflict":
        return "Worker removal state changed before execution. Refresh Workers.";
      case "worker_removal_operation_changed":
        return "The saved removal changed. Refresh Workers.";
      case "worker_not_found":
        return "The Worker was not found in this Workspace.";
      case "invalid_worker_remove":
        return "The removal request was invalid.";
      case "journal_handoff_incomplete":
        return "Journal handoff was incomplete.";
      default:
        return;
    }
  }
  // The embedded control problem has its own status, distinct from HTTP 400.
  const receipt = decodeProblem(message, 409, "application/problem+json", decodeRuntimeControl);
  if (receipt.kind !== "problem" || receipt.problem.type !== "urn:yoi:problem:runtime-control") return;
  const failure = receipt.problem.yoi_failure;
  if (failure.context.operations.length !== 0) return;
  switch (failure.details) {
    case "worker_not_stopped":
      return "The Worker was not stopped.";
    case "removal_blocked":
      return "Worker removal was blocked before execution.";
  }
}

export function parseWorkerCleanupRejection(value: unknown, status: number): string | undefined {
  const path = "Worker cleanup conflict";
  const item = object(value, path);
  exactKeys(item, ["error", "message", "diagnostics"], [], path);
  if (typeof item.message !== "string") return;
  const entries = diagnostics(item.diagnostics, "Worker cleanup conflict.diagnostics");
  if (entries.length !== 1 || entries[0].severity !== "error") return;
  if (status === 400 && item.error === "Bad Request" && entries[0].code === "workspace_cleanup_worker_removal_rejected") {
    return removalRefusal(entries[0].message);
  }
  if (status !== 409 || item.error !== "Conflict") return;
  switch (entries[0].code) {
    case "workspace_cleanup_plan_stale":
      return "The cleanup plan changed. Refresh Workers to review the latest plan.";
    case "workspace_cleanup_worker_blocked":
      return "The cleanup plan blocks deletion of this Worker.";
    case "workspace_cleanup_worker_pinned":
      return "The Worker is pinned.";
  }
}

export function parseRuntimeCleanupExecution(
  value: unknown,
): RuntimeCleanupExecutionResponse & { diagnosticsUnavailable?: boolean } {
  const item = object(value, "Runtime cleanup execution");
  exactKeys(
    item,
    [
      "workspace_id",
      "runtime_id",
      "executed_at",
      "results",
    ],
    ["plan_after", "diagnostics"],
    "Runtime cleanup execution",
  );
  // The server also copies plan_after diagnostics to the top level. Neither
  // copy is evidence of the operation's outcome.
  let observed: Diagnostic[] | undefined;
  try {
    observed = diagnostics(item.diagnostics, "Runtime cleanup execution.diagnostics");
  } catch (error) {
    if (!(error instanceof RuntimeWorkerValidationError)) throw error;
  }
  let plan_after: RuntimeCleanupPlanResponse | undefined;
  if (item.plan_after != null) {
    try {
      const plan = parseRuntimeCleanupPlan(item.plan_after);
      if (plan.workspace_id === item.workspace_id && plan.runtime_id === item.runtime_id) {
        plan_after = plan;
      }
    } catch {
      // 事後観測を利用できなくても、操作結果は独立して検証する。
    }
  }
  return {
    workspace_id: boundedString(
      item.workspace_id,
      "Runtime cleanup execution.workspace_id",
    ),
    runtime_id: boundedString(
      item.runtime_id,
      "Runtime cleanup execution.runtime_id",
    ),
    executed_at: boundedString(
      item.executed_at,
      "Runtime cleanup execution.executed_at",
    ),
    results: array(
      item.results,
      "Runtime cleanup execution.results",
      MAX_RESULTS,
    ).map(
      (entry, index) => executionResult(entry, `Runtime cleanup execution.results[${index}]`),
    ),
    plan_after,
    diagnostics: observed ?? [],
    ...(observed ? {} : { diagnosticsUnavailable: true }),
  };
}
