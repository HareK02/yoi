/** Runtime管理ではbinding_idを観測した登録条件として送る。
 * fingerprintはkey bytesの識別であり、bindingの再登録を識別する条件には使わない。
 * revoke adapterは確認値とcurrentFingerprintの一致を検査するが、Serverへの条件は
 * expected_binding_idである。画面は現在のfingerprintを両引数へ渡す。
 * 接続テストの表示条件は呼出側の画面が現在bindingと照合する。
 */
import type {
  CreateRemoteRuntimeRequest,
  Diagnostic,
  RemoveRuntimeRequest,
  RevokeRuntimeTrustKeyRequest,
  RuntimeIdentityAuthority,
  RuntimeManagementApiError,
  RuntimeManagementSummary,
  RuntimeRemovalOperationResponse,
  RuntimeRemovalOperationState,
  RuntimeSourceKind,
  RuntimeSourceStatus,
  RuntimeSourceSummary,
  RuntimeTrustAuditAction,
  RuntimeTrustAuditEntry,
  RuntimeTrustKeyRevealResponse,
  RuntimeTrustKeyState,
  RuntimeTrustKeyStatus,
  UpdateRemoteRuntimeRequest,
  WorkspaceRuntimeBindingSummary,
  WorkspaceRuntimeDetail,
  WorkspaceRuntimeListResponse,
  WorkspaceRuntimeResource,
} from "#lib/generated/runtime-api.ts";
import type { RepositoryApiError } from "#lib/generated/repository-api.ts";
import { parseUnambiguousJson } from "#lib/workspace/failure/receive.ts";
import {
  readBoundedText,
  ResponseByteLimitError,
  ResponseTextDecodeError,
  workspaceApiPath,
} from "./http.ts";
import {
  RuntimeControlHttpError,
  runtimeControlHttpError,
} from "#lib/workspace/failure/runtime-control.ts";

function isControlProblem(response: Response): boolean {
  return !response.ok &&
    (response.headers.get("content-type") ?? "").split(";")[0].trim()
        .toLowerCase() === "application/problem+json";
}

async function receiveControlProblem(response: Response): Promise<void> {
  if (isControlProblem(response)) {
    throw await runtimeControlHttpError(response);
  }
}

export type WorkspaceRuntimeList =
  & Omit<WorkspaceRuntimeListResponse, "diagnostics">
  & {
    diagnostics: Diagnostic[];
  };
export type ValidatedWorkspaceRuntimeDetail =
  & Omit<
    WorkspaceRuntimeDetail,
    "recent_audit"
  >
  & {
    recent_audit: RuntimeTrustAuditEntry[];
  };
export type RuntimeTrustConflictKind = "stale_binding" | "fingerprint_in_use";
export type RuntimeTrustConflictResponse = RuntimeManagementApiError & {
  error: RuntimeTrustConflictKind;
};

const LIMITS = {
  runtimeItems: 200,
  auditEntries: 20,
  hostIds: 128,
  diagnostics: 64,
  idBytes: 256,
  labelBytes: 512,
  kindBytes: 128,
  statusBytes: 128,
  noteBytes: 2_048,
  endpointBytes: 4_096,
  publicKeyBytes: 16 * 1_024,
  fingerprintBytes: 512,
  timestampBytes: 128,
  diagnosticCodeBytes: 128,
  diagnosticMessageBytes: 2_048,
  conflictMessageBytes: 1_024,
  responseBytes: 512 * 1_024,
} as const;

const SOURCE_KINDS = new Set<RuntimeSourceKind>([
  "embedded_worker_runtime",
  "remote_http",
]);
const SOURCE_STATUSES = new Set<RuntimeSourceStatus>(["active", "reserved"]);
const IDENTITY_AUTHORITIES = new Set<RuntimeIdentityAuthority>([
  "runtime_registry_projection",
  "server_runtime_configuration",
]);
const DIAGNOSTIC_SEVERITIES = new Set(["info", "warning", "error"]);
const TRUST_STATUSES = new Set<RuntimeTrustKeyStatus>([
  "unconfigured",
  "active",
  "revoked",
]);
const AUDIT_ACTIONS = new Set<RuntimeTrustAuditAction>([
  "created",
  "replaced",
  "reactivated",
  "revoked",
]);
const CONFLICT_KINDS = new Set<RuntimeTrustConflictKind>([
  "stale_binding",
  "fingerprint_in_use",
]);
const REMOVAL_OPERATION_STATES = new Set<RuntimeRemovalOperationState>([
  "pending",
  "cleanup_pending",
  "succeeded",
  "failed",
]);

const encoder = new TextEncoder();
type JsonObject = Record<string, unknown>;

export class RuntimeManagementValidationError extends Error {
  constructor(message: string) {
    super(message.slice(0, 256));
    this.name = "RuntimeManagementValidationError";
  }
}

export class RuntimeManagementAccessDenied extends Error {
  constructor(readonly status: 401 | 403) {
    super(
      "Runtime management access denied. Managing Runtimes requires Workspace owner permission.",
    );
    this.name = "RuntimeManagementAccessDenied";
  }
}

function requireRuntimeManagementAccess(response: Response): void {
  if (response.status === 401 || response.status === 403) {
    void response.body?.cancel().catch(() => {});
    throw new RuntimeManagementAccessDenied(response.status);
  }
}

export class RuntimeTrustConflictError extends Error {
  readonly conflict: RuntimeTrustConflictResponse;

  constructor(conflict: RuntimeTrustConflictResponse) {
    super(
      conflict.error === "stale_binding"
        ? "The Runtime binding changed. Inspect current trust before making another change."
        : "The public key fingerprint is already in use by another Runtime in this Workspace.",
    );
    this.name = "RuntimeTrustConflictError";
    this.conflict = conflict;
  }
}

export class RuntimeTrustRequestError extends Error {
  readonly field: "public_key" | null;

  constructor(message: string, field: "public_key" | null = null) {
    super(message.slice(0, 256));
    this.name = "RuntimeTrustRequestError";
    this.field = field;
  }
}

export class RuntimeRegistrationUnresolved extends Error {
  constructor(
    readonly outcome:
      | "local_registration_failed"
      | "observation_unavailable"
      | "unknown",
    reportedFailure?: string,
  ) {
    const explanation = outcome === "local_registration_failed"
      ? "Runtime registration saved, but local registration did not finish."
      : outcome === "observation_unavailable"
      ? "Runtime registration saved, but current details are unavailable."
      : "Registration outcome is unknown.";
    super(
      explanation +
        (reportedFailure ? ` ${reportedFailure}` : "") +
        " Inspect current Runtime settings before making another change. Do not register the Runtime again to check the result.",
    );
    this.name = "RuntimeRegistrationUnresolved";
  }
}

export class RuntimeRevocationObservationUnavailable extends Error {
  constructor() {
    super(
      "Workspace trust was revoked, but current Runtime details are unavailable. Reload the page to see current trust.",
    );
    this.name = "RuntimeRevocationObservationUnavailable";
  }
}

export class RuntimeRevocationUnresolved extends Error {
  constructor(reportedFailure?: string) {
    super(
      "Workspace trust revocation outcome is unknown." +
        (reportedFailure ? ` ${reportedFailure}` : "") +
        " Inspect current Runtime trust without revoking it again to check the result.",
    );
    this.name = "RuntimeRevocationUnresolved";
  }
}

export type RuntimeTrustRouteOperation = Readonly<{
  runtimeId: string;
  generation: number;
}>;

export class RuntimeTrustRouteFence {
  #runtimeId: string | null = null;
  #generation = 0;

  enter(runtimeId: string): number {
    if (this.#runtimeId !== runtimeId) {
      this.#runtimeId = runtimeId;
      this.#generation += 1;
    }
    return this.#generation;
  }

  capture(runtimeId: string): RuntimeTrustRouteOperation {
    return { runtimeId, generation: this.enter(runtimeId) };
  }

  isCurrent(operation: RuntimeTrustRouteOperation, runtimeId: string): boolean {
    return operation.runtimeId === runtimeId &&
      operation.generation === this.#generation &&
      this.#runtimeId === runtimeId;
  }
}

function fail(path: string, message: string): never {
  throw new RuntimeManagementValidationError(`${path} ${message}`);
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

function array(value: unknown, path: string, max: number): unknown[] {
  if (!Array.isArray(value)) return fail(path, "must be an array");
  if (value.length > max) {
    return fail(path, `must contain at most ${max} items`);
  }
  return value;
}

function boundedString(
  value: unknown,
  path: string,
  maxBytes: number,
  allowEmpty = false,
): string {
  if (typeof value !== "string") return fail(path, "must be a string");
  if (!allowEmpty && value.length === 0) return fail(path, "must not be empty");
  if (encoder.encode(value).byteLength > maxBytes) {
    return fail(path, `must be at most ${maxBytes} UTF-8 bytes`);
  }
  return value;
}

function boolean(value: unknown, path: string): boolean {
  if (typeof value !== "boolean") return fail(path, "must be a boolean");
  return value;
}

function safeInteger(value: unknown, path: string, minimum = 0): number {
  if (
    typeof value !== "number" || !Number.isSafeInteger(value) || value < minimum
  ) {
    return fail(path, `must be a safe integer of at least ${minimum}`);
  }
  return value;
}

function boundedIdentity(value: unknown, path: string): string {
  return boundedString(value, path, LIMITS.idBytes);
}

function optionalNullableString(
  value: unknown,
  path: string,
  maxBytes: number,
  allowEmpty = false,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return boundedString(value, path, maxBytes, allowEmpty);
}

function optionalIdentity(
  value: unknown,
  path: string,
): string | undefined {
  if (value === undefined || value === null) return undefined;
  return boundedIdentity(value, path);
}

function optionalNullableIdentity(
  value: unknown,
  path: string,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return boundedIdentity(value, path);
}

function timestamp(value: unknown, path: string): string {
  const result = boundedString(value, path, LIMITS.timestampBytes);
  if (
    !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/
      .test(result)
  ) {
    return fail(path, "must be an RFC 3339 timestamp");
  }
  return result;
}

function optionalNullableTimestamp(
  value: unknown,
  path: string,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return timestamp(value, path);
}

function enumValue<T extends string>(
  value: unknown,
  path: string,
  variants: ReadonlySet<T>,
): T {
  const result = boundedString(value, path, LIMITS.kindBytes);
  if (!variants.has(result as T)) {
    return fail(path, "contains an unknown enum value");
  }
  return result as T;
}

function diagnostic(value: unknown, path: string): Diagnostic {
  const item = object(value, path);
  exactKeys(item, ["code", "severity", "message"], [], path);
  const severity = enumValue(
    item.severity,
    `${path}.severity`,
    DIAGNOSTIC_SEVERITIES,
  ) as Diagnostic["severity"];
  return {
    code: boundedString(item.code, `${path}.code`, LIMITS.diagnosticCodeBytes),
    severity,
    message: boundedString(
      item.message,
      `${path}.message`,
      LIMITS.diagnosticMessageBytes,
      true,
    ),
  };
}

function runtimeSource(value: unknown, path: string): RuntimeSourceSummary {
  const item = object(value, path);
  exactKeys(item, ["kind", "status", "identity_authority", "note"], [], path);
  return {
    kind: enumValue(item.kind, `${path}.kind`, SOURCE_KINDS),
    status: enumValue(item.status, `${path}.status`, SOURCE_STATUSES),
    identity_authority: enumValue(
      item.identity_authority,
      `${path}.identity_authority`,
      IDENTITY_AUTHORITIES,
    ),
    note: boundedString(item.note, `${path}.note`, LIMITS.noteBytes, true),
  };
}

function runtimeBinding(
  value: unknown,
  path: string,
): WorkspaceRuntimeBindingSummary {
  const item = object(value, path);
  exactKeys(item, ["binding_id"], ["revoked_at"], path);
  return {
    binding_id: boundedIdentity(item.binding_id, `${path}.binding_id`),
    revoked_at:
      optionalNullableTimestamp(item.revoked_at, `${path}.revoked_at`) ?? null,
  };
}

function runtimeManagement(
  value: unknown,
  path: string,
): RuntimeManagementSummary {
  const item = object(value, path);
  exactKeys(
    item,
    [
      "built_in",
      "config_managed",
      "removable",
      "endpoint_configured",
      "token_ref_configured",
    ],
    ["binding"],
    path,
  );
  const builtIn = boolean(item.built_in, `${path}.built_in`);
  const binding = item.binding == null
    ? undefined
    : runtimeBinding(item.binding, `${path}.binding`);
  return {
    built_in: builtIn,
    config_managed: boolean(item.config_managed, `${path}.config_managed`),
    removable: boolean(item.removable, `${path}.removable`),
    endpoint_configured: boolean(
      item.endpoint_configured,
      `${path}.endpoint_configured`,
    ),
    token_ref_configured: boolean(
      item.token_ref_configured,
      `${path}.token_ref_configured`,
    ),
    ...(binding === undefined ? {} : { binding }),
  };
}

function runtimeResource(
  value: unknown,
  path: string,
): WorkspaceRuntimeResource {
  const item = object(value, path);
  exactKeys(
    item,
    [
      "management",
      "runtime_id",
      "label",
      "kind",
      "status",
      "source",
      "host_ids",
      "worker_creation_available",
      "os",
      "arch",
      "diagnostics",
    ],
    [],
    path,
  );
  const hostIds = array(item.host_ids, `${path}.host_ids`, LIMITS.hostIds).map(
    (entry, index) =>
      boundedString(
        entry,
        `${path}.host_ids[${index}]`,
        LIMITS.idBytes,
      ),
  );
  if (new Set(hostIds).size !== hostIds.length) {
    fail(`${path}.host_ids`, "must not contain duplicate IDs");
  }
  return {
    management: runtimeManagement(item.management, `${path}.management`),
    runtime_id: boundedString(
      item.runtime_id,
      `${path}.runtime_id`,
      LIMITS.idBytes,
    ),
    label: boundedString(item.label, `${path}.label`, LIMITS.labelBytes),
    kind: boundedString(item.kind, `${path}.kind`, LIMITS.kindBytes),
    status: boundedString(item.status, `${path}.status`, LIMITS.statusBytes),
    source: runtimeSource(item.source, `${path}.source`),
    host_ids: hostIds,
    worker_creation_available: boolean(
      item.worker_creation_available,
      `${path}.worker_creation_available`,
    ),
    os: boundedString(item.os, `${path}.os`, LIMITS.kindBytes, true),
    arch: boundedString(item.arch, `${path}.arch`, LIMITS.kindBytes, true),
    diagnostics: array(
      item.diagnostics,
      `${path}.diagnostics`,
      LIMITS.diagnostics,
    ).map((entry, index) => diagnostic(entry, `${path}.diagnostics[${index}]`)),
  };
}

function trustKey(value: unknown, path: string): RuntimeTrustKeyState {
  const item = object(value, path);
  exactKeys(
    item,
    ["status"],
    ["fingerprint", "binding_id", "created_at", "updated_at", "revoked_at"],
    path,
  );
  const result: RuntimeTrustKeyState = {
    status: enumValue(item.status, `${path}.status`, TRUST_STATUSES),
    fingerprint: optionalNullableString(
      item.fingerprint,
      `${path}.fingerprint`,
      LIMITS.fingerprintBytes,
    ),
    binding_id: optionalNullableIdentity(item.binding_id, `${path}.binding_id`),
    created_at: optionalNullableTimestamp(
      item.created_at,
      `${path}.created_at`,
    ),
    updated_at: optionalNullableTimestamp(
      item.updated_at,
      `${path}.updated_at`,
    ),
    revoked_at: optionalNullableTimestamp(
      item.revoked_at,
      `${path}.revoked_at`,
    ),
  };

  const hasBinding = result.status !== "unconfigured";
  if (
    hasBinding &&
    (result.fingerprint == null || result.binding_id == null ||
      result.created_at == null || result.updated_at == null)
  ) {
    fail(
      path,
      "must include fingerprint, binding_id, created_at, and updated_at",
    );
  }
  if (
    !hasBinding &&
    Object.entries(result).some(([key, entry]) =>
      key !== "status" && entry != null
    )
  ) {
    fail(path, "must not include binding values while unconfigured");
  }
  if (result.status === "revoked" && result.revoked_at == null) {
    fail(`${path}.revoked_at`, "is required for a revoked key");
  }
  if (result.status === "active" && result.revoked_at != null) {
    fail(`${path}.revoked_at`, "must be absent for an active key");
  }
  return result;
}

function auditEntry(value: unknown, path: string): RuntimeTrustAuditEntry {
  const item = object(value, path);
  exactKeys(
    item,
    ["action", "actor_account_id", "binding_id", "at"],
    ["old_fingerprint", "new_fingerprint"],
    path,
  );
  return {
    action: enumValue(item.action, `${path}.action`, AUDIT_ACTIONS),
    actor_account_id: boundedString(
      item.actor_account_id,
      `${path}.actor_account_id`,
      LIMITS.idBytes,
    ),
    old_fingerprint: optionalNullableString(
      item.old_fingerprint,
      `${path}.old_fingerprint`,
      LIMITS.fingerprintBytes,
    ),
    new_fingerprint: optionalNullableString(
      item.new_fingerprint,
      `${path}.new_fingerprint`,
      LIMITS.fingerprintBytes,
    ),
    binding_id: boundedIdentity(item.binding_id, `${path}.binding_id`),
    at: timestamp(item.at, `${path}.at`),
  };
}

export function parseWorkspaceRuntimeList(
  value: unknown,
): WorkspaceRuntimeList {
  const response = object(value, "Runtime list response");
  exactKeys(
    response,
    ["workspace_id", "limit", "items", "source", "diagnostics"],
    [],
    "Runtime list response",
  );
  const limit = safeInteger(response.limit, "Runtime list response.limit", 0);
  if (limit > LIMITS.runtimeItems) {
    fail(
      "Runtime list response.limit",
      `must not exceed ${LIMITS.runtimeItems}`,
    );
  }
  const items = array(
    response.items,
    "Runtime list response.items",
    LIMITS.runtimeItems,
  ).map((entry, index) =>
    runtimeResource(entry, `Runtime list response.items[${index}]`)
  );
  if (items.length > limit) {
    fail("Runtime list response.items", "must not exceed the declared limit");
  }
  return {
    workspace_id: boundedString(
      response.workspace_id,
      "Runtime list response.workspace_id",
      LIMITS.idBytes,
    ),
    limit,
    items,
    source: boundedString(
      response.source,
      "Runtime list response.source",
      LIMITS.kindBytes,
    ),
    diagnostics: array(
      response.diagnostics,
      "Runtime list response.diagnostics",
      LIMITS.diagnostics,
    ).map((entry, index) =>
      diagnostic(entry, `Runtime list response.diagnostics[${index}]`)
    ),
  };
}

export function parseWorkspaceRuntimeDetail(
  value: unknown,
): ValidatedWorkspaceRuntimeDetail {
  const response = object(value, "Runtime detail response");
  exactKeys(
    response,
    ["workspace_id", "runtime", "trust_key", "recent_audit"],
    ["endpoint"],
    "Runtime detail response",
  );
  return {
    workspace_id: boundedString(
      response.workspace_id,
      "Runtime detail response.workspace_id",
      LIMITS.idBytes,
    ),
    runtime: runtimeResource(
      response.runtime,
      "Runtime detail response.runtime",
    ),
    endpoint: optionalNullableString(
      response.endpoint,
      "Runtime detail response.endpoint",
      LIMITS.endpointBytes,
    ),
    trust_key: trustKey(
      response.trust_key,
      "Runtime detail response.trust_key",
    ),
    recent_audit: array(
      response.recent_audit,
      "Runtime detail response.recent_audit",
      LIMITS.auditEntries,
    ).map((entry, index) =>
      auditEntry(entry, `Runtime detail response.recent_audit[${index}]`)
    ),
  };
}

export function parseRuntimeTrustKeyRevealResponse(
  value: unknown,
): RuntimeTrustKeyRevealResponse {
  const response = object(value, "Runtime trust key reveal response");
  exactKeys(
    response,
    ["public_key"],
    [],
    "Runtime trust key reveal response",
  );
  return {
    public_key: boundedString(
      response.public_key,
      "Runtime trust key reveal response.public_key",
      LIMITS.publicKeyBytes,
    ),
  };
}

export function parseRuntimeTrustConflict(
  value: unknown,
): RuntimeTrustConflictResponse {
  const response = object(value, "Runtime trust conflict");
  exactKeys(
    response,
    ["error", "message"],
    ["current_binding_id", "current_fingerprint", "diagnostics"],
    "Runtime trust conflict",
  );
  return {
    error: enumValue(
      response.error,
      "Runtime trust conflict.error",
      CONFLICT_KINDS,
    ),
    message: boundedString(
      response.message,
      "Runtime trust conflict.message",
      LIMITS.conflictMessageBytes,
    ),
    current_binding_id: optionalIdentity(
      response.current_binding_id,
      "Runtime trust conflict.current_binding_id",
    ),
    current_fingerprint: optionalNullableString(
      response.current_fingerprint,
      "Runtime trust conflict.current_fingerprint",
      LIMITS.fingerprintBytes,
    ),
    ...(response.diagnostics === undefined ? {} : {
      diagnostics: array(
        response.diagnostics,
        "Runtime trust conflict.diagnostics",
        LIMITS.diagnostics,
      ).map((entry, index) =>
        diagnostic(entry, `Runtime trust conflict.diagnostics[${index}]`)
      ),
    }),
  };
}

export function parseRuntimeRemovalOperationResponse(
  value: unknown,
): RuntimeRemovalOperationResponse {
  const response = object(value, "Runtime removal response");
  exactKeys(
    response,
    [
      "operation_id",
      "workspace_id",
      "runtime_id",
      "state",
      "binding_removed",
      "runtime_registration_removed",
      "created_at",
      "updated_at",
    ],
    ["failure_category", "completed_at"],
    "Runtime removal response",
  );
  const runtimeRegistrationRemoved = response.runtime_registration_removed;
  if (
    runtimeRegistrationRemoved !== null &&
    typeof runtimeRegistrationRemoved !== "boolean"
  ) {
    return fail(
      "Runtime removal response.runtime_registration_removed",
      "must be a boolean or null",
    );
  }
  return {
    operation_id: boundedString(
      response.operation_id,
      "Runtime removal response.operation_id",
      LIMITS.idBytes,
    ),
    workspace_id: boundedString(
      response.workspace_id,
      "Runtime removal response.workspace_id",
      LIMITS.idBytes,
    ),
    runtime_id: boundedString(
      response.runtime_id,
      "Runtime removal response.runtime_id",
      LIMITS.idBytes,
    ),
    state: enumValue(
      response.state,
      "Runtime removal response.state",
      REMOVAL_OPERATION_STATES,
    ),
    binding_removed: boolean(
      response.binding_removed,
      "Runtime removal response.binding_removed",
    ),
    runtime_registration_removed: runtimeRegistrationRemoved,
    failure_category: optionalNullableString(
      response.failure_category,
      "Runtime removal response.failure_category",
      LIMITS.diagnosticCodeBytes,
    ),
    created_at: timestamp(
      response.created_at,
      "Runtime removal response.created_at",
    ),
    updated_at: timestamp(
      response.updated_at,
      "Runtime removal response.updated_at",
    ),
    completed_at: optionalNullableTimestamp(
      response.completed_at,
      "Runtime removal response.completed_at",
    ),
  };
}

async function readBoundedJson(response: Response): Promise<unknown> {
  try {
    return parseUnambiguousJson(
      await readBoundedText(response, LIMITS.responseBytes),
    );
  } catch (cause) {
    if (cause instanceof ResponseByteLimitError) {
      throw new RuntimeTrustRequestError(
        "Runtime trust response exceeds its byte limit",
      );
    }
    throw new RuntimeTrustRequestError(
      "Runtime trust response is not valid JSON",
    );
  }
}

function repositoryApiError(value: unknown): RepositoryApiError {
  const response = object(value, "Runtime trust error");
  exactKeys(
    response,
    ["error", "message"],
    ["diagnostics"],
    "Runtime trust error",
  );
  return {
    error: boundedString(
      response.error,
      "Runtime trust error.error",
      LIMITS.idBytes,
    ),
    message: boundedString(
      response.message,
      "Runtime trust error.message",
      LIMITS.conflictMessageBytes,
    ),
    ...(response.diagnostics === undefined ? {} : {
      diagnostics: array(
        response.diagnostics,
        "Runtime trust error.diagnostics",
        LIMITS.diagnostics,
      ).map((entry, index) =>
        diagnostic(entry, `Runtime trust error.diagnostics[${index}]`)
      ),
    }),
  };
}

function requestErrorFrom(
  value: unknown,
  status: number,
): RuntimeTrustRequestError {
  try {
    const response = object(value, "Runtime trust error");
    if ("details" in response) {
      exactKeys(
        response,
        ["error", "details"],
        [],
        "Runtime trust error",
      );
      boundedString(
        response.error,
        "Runtime trust error.error",
        LIMITS.idBytes,
      );
      return new RuntimeTrustRequestError(
        boundedString(
          response.details,
          "Runtime trust error.details",
          LIMITS.conflictMessageBytes,
        ),
      );
    }
    const error = repositoryApiError(response);
    const field = (error.diagnostics ?? []).some((entry) =>
        entry.code.startsWith("runtime_public_key_")
      )
      ? "public_key"
      : null;
    return new RuntimeTrustRequestError(error.message, field);
  } catch {
    return new RuntimeTrustRequestError(
      `Runtime trust request failed (${status})`,
    );
  }
}

function throwRuntimeTrustConflict(payload: unknown): never {
  let conflict: RuntimeTrustConflictResponse;
  try {
    conflict = parseRuntimeTrustConflict(payload);
  } catch {
    throw new RuntimeTrustRequestError(
      "Runtime trust conflict response was invalid",
    );
  }
  throw new RuntimeTrustConflictError(conflict);
}

function throwRuntimeCreationConflict(payload: unknown): never {
  let error: RepositoryApiError;
  try {
    error = repositoryApiError(payload);
  } catch {
    throw new RuntimeTrustRequestError(
      "Runtime trust conflict response was invalid",
    );
  }
  if (CONFLICT_KINDS.has(error.error as RuntimeTrustConflictKind)) {
    throwRuntimeTrustConflict(error);
  }
  throw requestErrorFrom(error, 409);
}

function mutationDetail(
  payload: unknown,
  workspaceId: string,
  runtimeId: string,
): ValidatedWorkspaceRuntimeDetail {
  let detail: ValidatedWorkspaceRuntimeDetail;
  try {
    detail = parseWorkspaceRuntimeDetail(payload);
  } catch {
    throw new RuntimeTrustRequestError("Runtime trust response was invalid");
  }
  if (
    detail.workspace_id !== workspaceId ||
    detail.runtime.runtime_id !== runtimeId
  ) {
    throw new RuntimeTrustRequestError(
      "Runtime trust response did not match the selected Runtime",
    );
  }
  return detail;
}

async function finishMutation(
  response: Response,
  workspaceId: string,
  runtimeId: string,
): Promise<WorkspaceRuntimeDetail> {
  requireRuntimeManagementAccess(response);
  await receiveControlProblem(response);
  const payload = await readBoundedJson(response);
  if (response.status === 409) throwRuntimeTrustConflict(payload);
  if (!response.ok) throw requestErrorFrom(payload, response.status);
  return mutationDetail(payload, workspaceId, runtimeId);
}

async function receiveMutationErrorCode(
  response: Response,
): Promise<string | undefined> {
  try {
    return repositoryApiError(await readBoundedJson(response)).error;
  } catch {
    // A malformed or interrupted response cannot prove that the mutation was accepted.
    return undefined;
  }
}

export function canonicalRuntimeRegistrationId(runtimeId: string): string {
  // Accept only the Server's public ID grammar on the original input. The same
  // value must identify the request, the response, and any unresolved result.
  if (
    !runtimeId || runtimeId.length > 96 || /[^A-Za-z0-9._-]/.test(runtimeId)
  ) {
    throw new RuntimeManagementValidationError(
      "Enter a Runtime identity of 1–96 ASCII letters, digits, periods, underscores, or hyphens.",
    );
  }
  return runtimeId;
}

export async function createRemoteRuntime(
  workspaceId: string,
  request: CreateRemoteRuntimeRequest,
  fetchImpl: typeof fetch = fetch,
): Promise<WorkspaceRuntimeResource> {
  const runtimeId = canonicalRuntimeRegistrationId(
    request.public_bundle.identity_id,
  );
  let response: Response;
  try {
    response = await fetchImpl(workspaceApiPath(workspaceId, "/runtimes"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    });
  } catch {
    throw new RuntimeRegistrationUnresolved("unknown");
  }
  requireRuntimeManagementAccess(response);
  if (isControlProblem(response)) {
    const failure = await runtimeControlHttpError(response);
    if (failure.status < 500 || failure.receipt.kind === "problem") {
      throw failure;
    }
    throw new RuntimeRegistrationUnresolved("unknown");
  }
  if (response.status >= 500) {
    const code = response.status === 500
      ? await receiveMutationErrorCode(response)
      : undefined;
    throw new RuntimeRegistrationUnresolved(
      code === "runtime_registration_saved_local_registration_failed"
        ? "local_registration_failed"
        : code === "runtime_registration_saved_observation_unavailable"
        ? "observation_unavailable"
        : "unknown",
    );
  }
  if (!response.ok) {
    const payload = await readBoundedJson(response);
    if (response.status === 409) throwRuntimeCreationConflict(payload);
    throw requestErrorFrom(payload, response.status);
  }
  try {
    const runtime = runtimeResource(
      await readBoundedJson(response),
      "Runtime create response",
    );
    const binding = runtime.management.binding;
    if (
      runtime.runtime_id === runtimeId &&
      binding && binding.revoked_at == null
    ) return runtime;
  } catch {
    // An invalid success body does not prove that nothing was saved.
  }
  throw new RuntimeRegistrationUnresolved("unknown");
}

export async function updateRemoteRuntime(
  workspaceId: string,
  runtimeId: string,
  request: UpdateRemoteRuntimeRequest,
  fetchImpl: typeof fetch = fetch,
): Promise<WorkspaceRuntimeDetail> {
  const response = await fetchImpl(
    workspaceApiPath(
      workspaceId,
      `/runtimes/${encodeURIComponent(runtimeId)}`,
    ),
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    },
  );
  return finishMutation(response, workspaceId, runtimeId);
}

// DELETEの成功DTOはbindingを返さない。送信時に固定した条件と操作IDをServerが
// 一対一に照合するため、その要求への直接の応答だけを確定根拠にする。
export type RuntimeRemovalIssue =
  | "transport"
  | "stream"
  | "size"
  | "encoding"
  | "json"
  | "format"
  | "status"
  | "mismatch"
  | "active_workers"
  | "default_runtime"
  | "stale_binding"
  | "rejected"
  | "denied";

export class RuntimeRemovalError extends Error {
  constructor(readonly issue: RuntimeRemovalIssue, readonly status?: number) {
    super(`Runtime removal: ${issue}`);
  }
}

const removalRejections = new Map([
  [400, "Bad Request"],
  [401, "Unauthorized"],
  [403, "Forbidden"],
  [409, "Conflict"],
]);

async function removalJson(response: Response): Promise<unknown> {
  const { status } = response;
  if (
    response.redirected ||
    response.headers.get("content-type")?.split(";")[0].trim().toLowerCase() !==
      "application/json"
  ) {
    throw new RuntimeRemovalError("format", status);
  }
  let text: string;
  try {
    text = await readBoundedText(response, LIMITS.responseBytes);
  } catch (error) {
    throw new RuntimeRemovalError(
      error instanceof ResponseByteLimitError
        ? "size"
        : error instanceof ResponseTextDecodeError
        ? "encoding"
        : "stream",
      status,
    );
  }
  try {
    return parseUnambiguousJson(text);
  } catch {
    throw new RuntimeRemovalError("json", status);
  }
}

// Date.parseは2月31日や24:00を翌月・翌日に補正する。offset適用前の
// 暦日をUTCで往復し、時分秒とoffset自体も範囲内か確認する。
function validRemovalTime(value: string): boolean {
  const match =
    /^(\d{4}-\d{2}-\d{2})T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d(?:\.\d+)?(?:Z|[+-](?:[01]\d|2[0-3]):[0-5]\d)$/
      .exec(value);
  if (!match) return false;
  const date = new Date(`${match[1]}T00:00:00Z`);
  return Number.isFinite(date.getTime()) &&
    date.toISOString().slice(0, 10) === match[1];
}

export async function removeRemoteRuntime(
  workspaceId: string,
  runtimeId: string,
  request: RemoveRuntimeRequest,
  fetchImpl: typeof fetch = fetch,
): Promise<RuntimeRemovalOperationResponse> {
  const { operation_id, expected_binding_id } = request;
  let response: Response;
  try {
    response = await fetchImpl(
      workspaceApiPath(
        workspaceId,
        `/runtimes/${encodeURIComponent(runtimeId)}`,
      ),
      {
        method: "DELETE",
        redirect: "error",
        signal: AbortSignal.timeout(30000),
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ operation_id, expected_binding_id }),
      },
    );
  } catch {
    throw new RuntimeRemovalError("transport");
  }
  await receiveControlProblem(response);
  const { status } = response;
  if (status !== 200 && !removalRejections.has(status)) {
    throw new RuntimeRemovalError("status", status);
  }
  const payload = await removalJson(response);
  if (status !== 200) {
    let error: RepositoryApiError;
    try {
      error = repositoryApiError(payload);
    } catch {
      throw new RuntimeRemovalError("format", status);
    }
    if (!error.message.trim()) throw new RuntimeRemovalError("format", status);
    const noDiagnostics = error.diagnostics?.length === 0;
    if (status === 409 && error.error === "stale_binding" && noDiagnostics) {
      throw new RuntimeRemovalError("stale_binding", status);
    }
    if (error.error !== removalRejections.get(status)) {
      throw new RuntimeRemovalError("format", status);
    }
    // Storeの事前拒否は空診断と定型文、Runtimeへの照会後は診断コードで返る。
    // 本文を表示したり、別のConflictの一部を拒否理由として拾ったりしない。
    if (status === 409) {
      if (
        noDiagnostics &&
        error.message ===
          "Runtime binding conflict: runtime_removal_config_reference_blocked"
      ) {
        throw new RuntimeRemovalError("default_runtime", status);
      }
      const blocked = noDiagnostics
        ? error.message ===
          "Runtime binding conflict: runtime_removal_active_worker_blocked"
        : error.diagnostics?.some((item) =>
          item.code === "runtime_removal_active_worker_blocked" &&
          item.severity === "error" && item.message.trim() !== ""
        );
      if (blocked) throw new RuntimeRemovalError("active_workers", status);
    }
    if (!noDiagnostics) throw new RuntimeRemovalError("format", status);
    throw new RuntimeRemovalError(
      status === 401 || status === 403 ? "denied" : "rejected",
      status,
    );
  }
  let operation: RuntimeRemovalOperationResponse;
  try {
    operation = parseRuntimeRemovalOperationResponse(payload);
  } catch {
    throw new RuntimeRemovalError("format", status);
  }
  if (
    operation.operation_id !== operation_id ||
    operation.workspace_id !== workspaceId || operation.runtime_id !== runtimeId
  ) throw new RuntimeRemovalError("mismatch", status);
  if (
    operation.state !== "succeeded" || !operation.binding_removed ||
    operation.runtime_registration_removed !== true ||
    operation.failure_category != null || !operation.completed_at ||
    operation.completed_at !== operation.updated_at ||
    !validRemovalTime(operation.created_at) ||
    !validRemovalTime(operation.updated_at)
  ) throw new RuntimeRemovalError("format", status);
  return operation;
}

export async function revealRuntimeTrustKey(
  workspaceId: string,
  runtimeId: string,
): Promise<RuntimeTrustKeyRevealResponse> {
  const response = await fetch(
    workspaceApiPath(
      workspaceId,
      `/runtimes/${encodeURIComponent(runtimeId)}/trust-key`,
    ),
  );
  requireRuntimeManagementAccess(response);
  await receiveControlProblem(response);
  const payload = await readBoundedJson(response);
  if (!response.ok) throw requestErrorFrom(payload, response.status);
  return parseRuntimeTrustKeyRevealResponse(payload);
}

export async function previewRuntimePublicKeyFingerprint(
  publicKey: string,
): Promise<string> {
  const normalized = publicKey.trim();
  const prefix = "yoi-ed25519-pub:v1:";
  if (!normalized.startsWith(prefix)) {
    throw new RuntimeTrustRequestError(
      `Public key must start with ${prefix}`,
    );
  }
  const encoded = normalized.slice(prefix.length);
  if (!/^[A-Za-z0-9_-]+$/.test(encoded)) {
    throw new RuntimeTrustRequestError("Public key encoding is invalid");
  }
  const padded = encoded.replaceAll("-", "+").replaceAll("_", "/") +
    "=".repeat((4 - (encoded.length % 4)) % 4);
  let decoded: string;
  try {
    decoded = atob(padded);
  } catch {
    throw new RuntimeTrustRequestError("Public key encoding is invalid");
  }
  if (decoded.length !== 32) {
    throw new RuntimeTrustRequestError("Public key must contain 32 bytes");
  }
  const bytes = Uint8Array.from(
    decoded,
    (character) => character.charCodeAt(0),
  );
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  const hex = Array.from(digest, (byte) => byte.toString(16).padStart(2, "0"))
    .join("");
  return `sha256:${hex}`;
}

export async function revokeRuntimeTrustKey(
  workspaceId: string,
  runtimeId: string,
  request: RevokeRuntimeTrustKeyRequest,
  currentFingerprint: string,
  confirmation: string,
  fetchImpl: typeof fetch = fetch,
): Promise<
  ValidatedWorkspaceRuntimeDetail & { trust_key: { binding_id: string } }
> {
  if (!currentFingerprint || confirmation.trim() !== currentFingerprint) {
    throw new RuntimeTrustRequestError(
      "Enter the current fingerprint exactly before revoking Workspace trust.",
    );
  }
  const expectedBinding = boundedIdentity(
    request.expected_binding_id,
    "expected_binding_id",
  );
  let response: Response;
  try {
    response = await fetchImpl(
      workspaceApiPath(
        workspaceId,
        `/runtimes/${encodeURIComponent(runtimeId)}/trust-key`,
      ),
      {
        method: "DELETE",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ expected_binding_id: expectedBinding }),
      },
    );
  } catch {
    throw new RuntimeRevocationUnresolved();
  }
  requireRuntimeManagementAccess(response);
  if (isControlProblem(response)) {
    const failure = await runtimeControlHttpError(response);
    if (failure.status < 500) throw failure;
    throw new RuntimeRevocationUnresolved(
      failure.receipt.kind === "problem" ? failure.message : undefined,
    );
  }
  if (response.status >= 500) {
    if (
      response.status === 500 &&
      await receiveMutationErrorCode(response) ===
        "runtime_revocation_confirmed_observation_unavailable"
    ) throw new RuntimeRevocationObservationUnavailable();
    throw new RuntimeRevocationUnresolved();
  }
  if (!response.ok) {
    const payload = await readBoundedJson(response);
    if (response.status === 409) throwRuntimeTrustConflict(payload);
    throw requestErrorFrom(payload, response.status);
  }
  try {
    const detail = mutationDetail(
      await readBoundedJson(response),
      workspaceId,
      runtimeId,
    );
    const binding = detail.runtime.management.binding;
    const key = detail.trust_key;
    // Revocation changes the binding ID without changing the key. Both views
    // must describe that same revoked binding, not an active successor.
    if (
      key.status === "revoked" && key.fingerprint === currentFingerprint &&
      binding && binding.binding_id !== expectedBinding &&
      binding.binding_id === key.binding_id &&
      binding.revoked_at === key.revoked_at
    ) {
      return {
        ...detail,
        trust_key: { ...key, binding_id: binding.binding_id },
      };
    }
  } catch {
    // An invalid success body does not prove that the DELETE did not commit.
  }
  throw new RuntimeRevocationUnresolved();
}

const removalMessages: Record<RuntimeRemovalIssue, string> = {
  transport: "No response received.",
  stream: "Response interrupted.",
  size: "Response too large.",
  encoding: "Invalid UTF-8.",
  json: "Response contains invalid JSON.",
  format: "Unexpected response format.",
  status: "Unexpected HTTP status.",
  mismatch: "Response does not match this removal.",
  active_workers: "Cannot remove a Runtime with active Workers.",
  default_runtime:
    "Cannot remove the default Runtime. Reload before editing settings.",
  stale_binding: "The Runtime registration changed. Reload before removal.",
  rejected: "The request did not meet the removal requirements.",
  denied: "Access denied.",
};

export function removalNotice(error: unknown): string {
  if (error instanceof RuntimeControlHttpError) {
    const { receipt, status } = error;
    const message = receipt.kind === "problem"
      ? "Server reported an error."
      : receipt.kind === "too_large"
      ? removalMessages.size
      : receipt.kind === "transport"
      ? removalMessages.stream
      : removalMessages.format;
    return `Removal unconfirmed (HTTP ${status}). ${message}`;
  }
  if (!(error instanceof RuntimeRemovalError)) return "Removal unconfirmed.";
  const status = error.status ? ` (HTTP ${error.status})` : "";
  const message = removalMessages[error.issue];
  switch (error.issue) {
    case "denied":
    case "active_workers":
    case "default_runtime":
    case "stale_binding":
    case "rejected":
      return `Removal rejected${status}. ${message}`;
    default:
      return `Removal unconfirmed${status}. ${message}`;
  }
}
