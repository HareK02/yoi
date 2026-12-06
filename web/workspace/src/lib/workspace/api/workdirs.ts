import type {
  DomainFailureDetails,
  WorkdirManagementOperation,
} from "#lib/generated/domain-failures.ts";
import { decodeDomainFailureDetails } from "#lib/workspace/failure/domains.ts";
import { failureNotice } from "#lib/workspace/failure/model.ts";
import {
  decodeFailure,
  type FailureReceipt,
  receiveProblem,
} from "#lib/workspace/failure/receive.ts";
import {
  type ApiResult,
  readBoundedJson,
  ResponseByteLimitError,
  ResponseTextDecodeError,
  workspaceApiPath,
} from "./http.ts";
import type {
  ExternalWorkdirPermissions,
  WorkingDirectoryCleanupTarget,
  WorkingDirectoryCreateRequest,
  WorkingDirectoryCreateResponse,
  WorkingDirectoryDetailResponse,
  WorkingDirectoryFilesystemCapacityResponse,
  WorkingDirectoryListResponse,
  WorkingDirectoryManagementDiagnostic,
  WorkingDirectoryOccupancy,
  WorkingDirectoryRemovalResponse,
  WorkingDirectorySource,
  WorkingDirectorySummary,
} from "../../generated/workdir-api.ts";

const SUMMARY_KEYS = new Set([
  "working_directory_id",
  "display_name",
  "source",
  "creation_selector",
  "creation_ref",
  "creation_tree",
  "current_selector",
  "current_ref",
  "current_tree",
  "observed_at_epoch_seconds",
  "materializer_kind",
  "cleanup_target",
  "status",
  "cleanliness",
  "occupied_by",
]);
const CREATE_REQUEST_KEYS = new Set([
  "runtime_id",
  "display_name",
  "repository_key",
  "selector",
  "operation_id",
]);
const DIAGNOSTIC_KEYS = new Set(["code", "severity", "message", "failure"]);
const CLEANUP_TARGET_KEYS = new Set([
  "kind",
  "working_directory_id",
  "repository_key",
]);
const OCCUPANCY_KEYS = new Set([
  "runtime_id",
  "worker_id",
  "display_name",
  "linked_at",
]);

const CAPACITY_RESPONSE_KEYS = new Set([
  "workspace_id",
  "working_directory_id",
  "capacity",
]);
const CAPACITY_KEYS = new Set([
  "path",
  "observed_at_epoch_millis",
  "total_bytes",
  "free_bytes",
  "available_bytes",
  "inodes",
]);
const INODE_KEYS = new Set(["total", "free"]);
const U64_MAX_DECIMAL = "18446744073709551615";

function capacityCount(record: Record<string, unknown>, key: string): string {
  const value = record[key];
  if (
    typeof value !== "string" || !/^(0|[1-9][0-9]*)$/.test(value) ||
    value.length > U64_MAX_DECIMAL.length ||
    (value.length === U64_MAX_DECIMAL.length && value > U64_MAX_DECIMAL)
  ) {
    throw new Error(`${key} must be a canonical decimal u64 string`);
  }
  return value;
}

export function parseWorkingDirectoryFilesystemCapacityResponse(
  value: unknown,
  workspaceId: string,
  workingDirectoryId: string,
): WorkingDirectoryFilesystemCapacityResponse {
  const record = exactRecord(
    value,
    CAPACITY_RESPONSE_KEYS,
    "Workdir filesystem capacity response",
  );
  const workspace_id = stringField(record, "workspace_id");
  const working_directory_id = stringField(record, "working_directory_id");
  if (
    workspace_id !== workspaceId || working_directory_id !== workingDirectoryId
  ) {
    throw new Error("Workdir filesystem capacity response identity mismatch");
  }
  const capacity = exactRecord(
    record.capacity,
    CAPACITY_KEYS,
    "Workdir filesystem capacity",
  );
  if (capacity.path !== "") {
    throw new Error(
      "Workdir filesystem capacity must describe the logical root",
    );
  }
  const observed_at_epoch_millis = capacity.observed_at_epoch_millis;
  if (
    typeof observed_at_epoch_millis !== "number" ||
    !Number.isSafeInteger(observed_at_epoch_millis) ||
    observed_at_epoch_millis < 0
  ) {
    throw new Error(
      "Workdir filesystem capacity timestamp must be a non-negative safe integer",
    );
  }
  const inodes = capacity.inodes === null
    ? null
    : exactRecord(capacity.inodes, INODE_KEYS, "Workdir filesystem inodes");
  return {
    workspace_id,
    working_directory_id,
    capacity: {
      path: "",
      observed_at_epoch_millis,
      total_bytes: capacityCount(capacity, "total_bytes"),
      free_bytes: capacityCount(capacity, "free_bytes"),
      available_bytes: capacityCount(capacity, "available_bytes"),
      inodes: inodes === null ? null : {
        total: capacityCount(inodes, "total"),
        free: capacityCount(inodes, "free"),
      },
    },
  };
}

export type WorkingDirectoryFilesystemCapacityApiResult =
  & ApiResult<WorkingDirectoryFilesystemCapacityResponse>
  & {
    receipt?: FailureReceipt<DomainFailureDetails>;
  };

export async function fetchWorkingDirectoryFilesystemCapacity(
  workspaceId: string,
  workingDirectoryId: string,
  fetchFn: typeof fetch = fetch,
): Promise<WorkingDirectoryFilesystemCapacityApiResult> {
  let response: Response;
  try {
    response = await fetchFn(
      workspaceApiPath(
        workspaceId,
        `/working-directories/${
          encodeURIComponent(workingDirectoryId)
        }/filesystem-capacity`,
      ),
      { method: "GET", credentials: "same-origin" },
    );
  } catch {
    const receipt: FailureReceipt<DomainFailureDetails> = { kind: "transport" };
    return { data: null, error: failureNotice(receipt).explanation, receipt };
  }
  if (!response.ok) {
    let receipt = await receiveProblem(response, decodeDomainFailureDetails);
    if (receipt.kind === "problem") {
      const failure = receipt.problem.yoi_failure;
      if (
        failure.domain !== "workdir" || !("operation" in failure.details) ||
        failure.details.operation !== "filesystem_capacity"
      ) {
        receipt = { kind: "unsupported" };
      }
    }
    return {
      data: null,
      status: response.status,
      error: failureNotice(receipt).explanation,
      receipt,
    };
  }
  let payload: unknown;
  try {
    payload = await readBoundedJson(response, 16 * 1024);
  } catch (error) {
    const receipt: FailureReceipt<DomainFailureDetails> = {
      kind: error instanceof ResponseByteLimitError
        ? "too_large"
        : error instanceof ResponseTextDecodeError ||
            error instanceof SyntaxError
        ? "invalid"
        : "transport",
    };
    return { data: null, error: failureNotice(receipt).explanation, receipt };
  }
  try {
    return {
      data: parseWorkingDirectoryFilesystemCapacityResponse(
        payload,
        workspaceId,
        workingDirectoryId,
      ),
      error: null,
    };
  } catch {
    const receipt: FailureReceipt<DomainFailureDetails> = { kind: "invalid" };
    return { data: null, error: failureNotice(receipt).explanation, receipt };
  }
}

export function parseWorkingDirectoryListResponse(
  value: unknown,
): WorkingDirectoryListResponse {
  const record = exactRecord(
    value,
    new Set(["workspace_id", "items", "diagnostics"]),
    "Workdir list response",
  );
  return {
    workspace_id: stringField(record, "workspace_id"),
    items: arrayField(record, "items").map(parseWorkingDirectorySummary),
    diagnostics: arrayField(record, "diagnostics").map(parseDiagnostic),
  };
}

export function parseWorkingDirectoryRemovalResponse(
  value: unknown,
): WorkingDirectoryRemovalResponse {
  const record = exactRecord(
    value,
    new Set([
      "working_directory_id",
      "disposition",
      "retryable",
      "failure_category",
    ]),
    "Workdir removal response",
  );
  const working_directory_id = stringField(record, "working_directory_id");
  const category = record.failure_category;
  if (
    working_directory_id.length > 128 ||
    (category != null &&
      (typeof category !== "string" || category.length > 128))
  ) {
    throw new Error("Invalid Workdir removal response");
  }
  return {
    working_directory_id,
    disposition: enumField(record, "disposition", [
      "removed",
      "retained",
      "attention_required",
    ]),
    retryable: booleanField(record, "retryable", "Workdir removal response"),
    failure_category: category as string | null | undefined,
  };
}

export function parseWorkingDirectoryDetailResponse(
  value: unknown,
): WorkingDirectoryDetailResponse {
  const record = parseDetailRecord(value, "Workdir detail response");
  const response: WorkingDirectoryDetailResponse = {
    workspace_id: stringField(record, "workspace_id"),
    item: parseWorkingDirectorySummary(record.item),
    diagnostics: arrayField(record, "diagnostics").map(parseDiagnostic),
  };
  if (record.runtime_id !== undefined) {
    response.runtime_id = record.runtime_id === null
      ? null
      : stringField(record, "runtime_id");
  }
  return response;
}

export function parseWorkingDirectoryCreateResponse(
  value: unknown,
): WorkingDirectoryCreateResponse {
  const record = parseDetailRecord(value, "Workdir create response");
  return {
    workspace_id: stringField(record, "workspace_id"),
    runtime_id: stringField(record, "runtime_id"),
    item: parseWorkingDirectorySummary(record.item),
    diagnostics: arrayField(record, "diagnostics").map(parseDiagnostic),
  };
}

export function validateWorkingDirectoryCreateRequest(
  value: unknown,
): WorkingDirectoryCreateRequest {
  const record = exactRecord(
    value,
    CREATE_REQUEST_KEYS,
    "Workdir create request",
  );
  const request: WorkingDirectoryCreateRequest = {
    repository_key: stringField(record, "repository_key"),
  };
  assignOptionalString(request, record, "runtime_id");
  assignOptionalString(request, record, "display_name");
  assignOptionalString(request, record, "selector");
  assignOptionalString(request, record, "operation_id");
  return request;
}

function parseDetailRecord(
  value: unknown,
  label: string,
): Record<string, unknown> {
  return exactRecord(
    value,
    new Set(["workspace_id", "runtime_id", "item", "diagnostics"]),
    label,
  );
}

export function parseWorkingDirectorySummary(
  value: unknown,
): WorkingDirectorySummary {
  const record = exactRecord(value, SUMMARY_KEYS, "Workdir summary");
  const summary: WorkingDirectorySummary = {
    working_directory_id: stringField(record, "working_directory_id"),
    source: parseWorkingDirectorySource(record.source),
    materializer_kind: enumField(record, "materializer_kind", [
      "runtime_git_clone",
      "client_hosted_external",
      "logical_workspace_config",
    ]),
    status: enumField(record, "status", [
      "active",
      "cleanup_pending",
      "corrupted",
      "not_found",
      "unknown",
    ]),
  };
  assignOptionalString(summary, record, "display_name");
  assignOptionalString(summary, record, "creation_selector");
  assignOptionalString(summary, record, "creation_ref");
  assignOptionalString(summary, record, "creation_tree");
  assignOptionalString(summary, record, "current_selector");
  assignOptionalString(summary, record, "current_ref");
  assignOptionalString(summary, record, "current_tree");
  assignOptionalString(summary, record, "cleanliness");
  if (record.observed_at_epoch_seconds !== undefined) {
    const observedAt = record.observed_at_epoch_seconds;
    if (observedAt === null) {
      summary.observed_at_epoch_seconds = null;
    } else {
      if (!Number.isSafeInteger(observedAt) || Number(observedAt) < 0) {
        throw new Error(
          "Workdir summary.observed_at_epoch_seconds must be a non-negative safe integer or null",
        );
      }
      summary.observed_at_epoch_seconds = Number(observedAt);
    }
  }
  if (record.cleanup_target !== undefined) {
    summary.cleanup_target = record.cleanup_target === null
      ? null
      : parseCleanupTarget(record.cleanup_target);
  }
  if (record.occupied_by !== undefined) {
    summary.occupied_by = record.occupied_by === null
      ? null
      : parseOccupancy(record.occupied_by);
  }
  return summary;
}

function parseWorkingDirectorySource(value: unknown): WorkingDirectorySource {
  const source = exactRecord(
    value,
    new Set([
      "kind",
      "repository_key",
      "grant_id",
      "grant_permissions",
      "access",
      "content_path",
      "purpose",
    ]),
    "Workdir source",
  );
  const kind = stringField(source, "kind");
  if (kind === "workspace_config") {
    if (
      source.repository_key !== undefined || source.grant_id !== undefined ||
      source.grant_permissions !== undefined
    ) {
      throw new Error(
        "Logical config source must not contain repository or External authority",
      );
    }
    const access = stringField(source, "access");
    if (access !== "read_only" && access !== "read_write") {
      throw new Error("Logical config access has an unsupported value");
    }
    const content_path = stringField(source, "content_path");
    if (content_path !== "/workspace-config") {
      throw new Error("Logical config must reference its WIP content entrance");
    }
    return {
      kind,
      access,
      content_path,
      purpose: stringField(source, "purpose"),
    };
  }
  if (
    source.access !== undefined || source.content_path !== undefined ||
    source.purpose !== undefined
  ) {
    throw new Error(
      "Filesystem Workdir source must not contain logical config metadata",
    );
  }
  if (kind === "repository") {
    if (
      source.grant_id !== undefined || source.grant_permissions !== undefined
    ) {
      throw new Error(
        "Repository Workdir source must not contain External grant authority",
      );
    }
    return {
      kind,
      repository_key: stringField(source, "repository_key"),
    };
  }
  if (kind === "external_grant") {
    if (source.repository_key !== undefined) {
      throw new Error(
        "External Workdir source must not contain repository_key",
      );
    }
    return {
      kind,
      grant_id: stringField(source, "grant_id"),
      grant_permissions: parseExternalWorkdirGrantPermissions(
        source.grant_permissions,
        "External Workdir grant permissions",
      ),
    };
  }
  throw new Error("Workdir source.kind has an unsupported value");
}

export function parseExternalWorkdirPermissions(
  value: unknown,
  label = "External Workdir permissions",
): ExternalWorkdirPermissions {
  const permissions = exactRecord(
    value,
    new Set(["read", "write", "command"]),
    label,
  );
  return {
    read: booleanField(permissions, "read", label),
    write: booleanField(permissions, "write", label),
    command: booleanField(permissions, "command", label),
  };
}

export function parseExternalWorkdirGrantPermissions(
  value: unknown,
  label = "External Workdir grant permissions",
): ExternalWorkdirPermissions {
  const permissions = parseExternalWorkdirPermissions(value, label);
  const hierarchical = permissions.read &&
    (!permissions.command || permissions.write);
  if (!hierarchical) {
    throw new Error(
      `${label} must be READ=(true,false,false), WRITE=(true,true,false), or COMMAND=(true,true,true)`,
    );
  }
  return permissions;
}

function parseCleanupTarget(value: unknown): WorkingDirectoryCleanupTarget {
  const record = exactRecord(
    value,
    CLEANUP_TARGET_KEYS,
    "Workdir cleanup target",
  );
  return {
    kind: stringField(record, "kind"),
    working_directory_id: stringField(record, "working_directory_id"),
    repository_key: stringField(record, "repository_key"),
  };
}

function parseOccupancy(value: unknown): WorkingDirectoryOccupancy {
  const record = exactRecord(value, OCCUPANCY_KEYS, "Workdir occupancy");
  return {
    runtime_id: stringField(record, "runtime_id"),
    worker_id: stringField(record, "worker_id"),
    display_name: stringField(record, "display_name"),
    linked_at: stringField(record, "linked_at"),
  };
}

function parseDiagnostic(value: unknown): WorkingDirectoryManagementDiagnostic {
  const record = exactRecord(value, DIAGNOSTIC_KEYS, "Workdir diagnostic");
  // Optional evidence cannot invalidate the inventory/status or invent a cause
  // for historical diagnostics. Only the shared receiver interprets its bytes.
  const evidence = typeof record.failure === "string"
    ? decodeFailure(record.failure, decodeDomainFailureDetails)
    : null;
  const known = evidence?.kind === "known" &&
    evidence.failure.domain === "workdir_management";
  return {
    code: stringField(record, "code"),
    severity: enumField(record, "severity", ["info", "warning", "error"]),
    message: known
      ? evidence.failure.explanation
      : stringField(record, "message"),
    ...(known ? { failure: record.failure as string } : {}),
  };
}

function exactRecord(
  value: unknown,
  keys: ReadonlySet<string>,
  label: string,
): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new Error(`${label} must be an object`);
  }
  const record = value as Record<string, unknown>;
  for (const key of Object.keys(record)) {
    if (!keys.has(key)) {
      throw new Error(`${label} contains unknown field ${key}`);
    }
  }
  return record;
}

function stringField(record: Record<string, unknown>, key: string): string {
  const value = record[key];
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`${key} must be a non-empty string`);
  }
  return value;
}

function booleanField(
  record: Record<string, unknown>,
  key: string,
  label: string,
): boolean {
  const value = record[key];
  if (typeof value !== "boolean") {
    throw new Error(`${label}.${key} must be a boolean`);
  }
  return value;
}

function arrayField(record: Record<string, unknown>, key: string): unknown[] {
  const value = record[key];
  if (!Array.isArray(value)) throw new Error(`${key} must be an array`);
  return value;
}

function enumField<T extends string>(
  record: Record<string, unknown>,
  key: string,
  values: readonly T[],
): T {
  const value = record[key];
  if (typeof value !== "string" || !values.includes(value as T)) {
    throw new Error(`${key} has an unsupported value`);
  }
  return value as T;
}

function assignOptionalString<T extends object>(
  target: T,
  source: Record<string, unknown>,
  key: string,
): void {
  const value = source[key];
  if (value === undefined) return;
  if (value === null) {
    (target as Record<string, unknown>)[key] = null;
    return;
  }
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`${key} must be a non-empty string or null`);
  }
  (target as Record<string, unknown>)[key] = value;
}

export class WorkdirManagementHttpError extends Error {
  constructor(
    readonly status: number,
    readonly receipt: FailureReceipt<DomainFailureDetails>,
  ) {
    super(failureNotice(receipt).explanation);
    this.name = "WorkdirManagementHttpError";
  }
}

export async function workdirManagementResponseError(
  response: Response,
  operation: WorkdirManagementOperation,
): Promise<WorkdirManagementHttpError> {
  let receipt = await receiveProblem(response, decodeDomainFailureDetails);
  if (receipt.kind === "problem") {
    const failure = receipt.problem.yoi_failure;
    if (
      failure.domain !== "workdir_management" ||
      !("operation" in failure.details) ||
      failure.details.operation !== operation
    ) {
      receipt = { kind: "unsupported" };
    }
  }
  return new WorkdirManagementHttpError(response.status, receipt);
}

export async function loadWorkdirJson<T>(
  fetchFn: typeof fetch,
  path: string,
  parse: (value: unknown) => T,
  init?: RequestInit,
): Promise<ApiResult<T>> {
  try {
    const response = await fetchFn(path, init);
    if (!response.ok) {
      const error = await workdirManagementResponseError(response, "list");
      return { data: null, status: response.status, error: error.message };
    }
    return {
      data: parse(await readBoundedJson(response, 512 * 1024)),
      error: null,
    };
  } catch {
    return { data: null, error: "Workdir inventory could not be loaded" };
  }
}
