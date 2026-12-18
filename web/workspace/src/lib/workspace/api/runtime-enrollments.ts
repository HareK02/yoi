import type {
  RuntimeEnrollment,
  RuntimeEnrollmentDecision,
  RuntimeEnrollmentDecisionRequest,
  RuntimeEnrollmentIntent,
  RuntimeEnrollmentListResponse,
} from "#lib/generated/runtime-api.ts";
export type {
  RuntimeEnrollment,
  RuntimeEnrollmentDecision,
  RuntimeEnrollmentListResponse,
} from "#lib/generated/runtime-api.ts";
import { readBoundedJson, workspaceApiPath } from "./http.ts";
import { parseRuntimeConnectionTestResponse } from "./runtime-connection.ts";
import { runtimeControlHttpError } from "#lib/workspace/failure/runtime-control.ts";

const MAX_RESPONSE_BYTES = 512 * 1024;
const MAX_ITEMS = 100;
const encoder = new TextEncoder();

function invalid(): never {
  throw new Error(
    "Runtime enrollment response is invalid. Refresh enrollments to read current state.",
  );
}
function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) invalid();
  return value as Record<string, unknown>;
}
function keys(
  value: Record<string, unknown>,
  required: string[],
  optional: string[] = [],
): void {
  if (
    required.some((key) => !Object.hasOwn(value, key)) ||
    Object.keys(value).some((key) =>
      !required.includes(key) && !optional.includes(key)
    )
  ) invalid();
}
function text(value: unknown, max = 256, allowEmpty = false): string {
  if (
    typeof value !== "string" || (!allowEmpty && !value.length) ||
    value.includes("\0") || encoder.encode(value).length > max
  ) invalid();
  return value;
}
function nullableText(
  value: unknown,
  max = 256,
  allowEmpty = false,
): string | null {
  return value == null ? null : text(value, max, allowEmpty);
}

export function parseRuntimeEnrollment(
  value: unknown,
  workspaceId: string,
): RuntimeEnrollment {
  const item = record(value);
  keys(item, ["enrollment_id", "intent", "state", "binding_current"], [
    "binding_id",
    "connection_test",
    "follow_up",
  ]);
  const intent = record(item.intent);
  keys(intent, [
    "requested_at",
    "workspace_id",
    "workspace_key_id",
    "public_bundle",
    "endpoint",
  ], ["display_name"]);
  const bundle = record(intent.public_bundle);
  keys(bundle, ["identity_id", "public_key"]);
  if (
    intent.workspace_id !== workspaceId ||
    typeof item.binding_current !== "boolean" ||
    typeof item.state !== "string" ||
    !["expired", "pending", "approved", "rejected"].includes(item.state)
  ) invalid();
  const bindingId = nullableText(item.binding_id);
  if (
    (item.state === "approved") !== (bindingId !== null) ||
    (item.state !== "approved" && item.binding_current)
  ) invalid();
  const connectionTest = item.connection_test == null
    ? null
    : parseRuntimeConnectionTestResponse(item.connection_test);
  if (
    item.connection_test != null &&
    (!connectionTest || connectionTest.workspace_id !== workspaceId ||
      connectionTest.binding_id !== bindingId ||
      connectionTest.runtime_id !== bundle.identity_id || !item.binding_current)
  ) invalid();
  const followUp = item.follow_up;
  if (
    followUp != null &&
    (item.state !== "approved" || !item.binding_current || connectionTest ||
      (followUp !== "binding_observation_unavailable" &&
        followUp !== "local_registration_failed" &&
        followUp !== "connection_observation_unavailable"))
  ) invalid();
  return {
    enrollment_id: text(item.enrollment_id),
    intent: {
      requested_at: text(intent.requested_at, 32),
      workspace_id: text(intent.workspace_id),
      workspace_key_id: text(intent.workspace_key_id),
      public_bundle: {
        identity_id: text(bundle.identity_id),
        public_key: text(bundle.public_key, 1024),
      },
      endpoint: text(intent.endpoint, 4096),
      display_name: nullableText(intent.display_name, 512, true),
    },
    state: item.state as RuntimeEnrollment["state"],
    binding_id: bindingId,
    binding_current: item.binding_current,
    connection_test: connectionTest,
    ...(followUp == null ? {} : { follow_up: followUp }),
  };
}

export function parseRuntimeEnrollmentList(
  value: unknown,
  workspaceId: string,
): RuntimeEnrollmentListResponse {
  const response = record(value);
  keys(response, ["items"]);
  if (!Array.isArray(response.items) || response.items.length > MAX_ITEMS) {
    invalid();
  }
  const items = response.items.map((item) =>
    parseRuntimeEnrollment(item, workspaceId)
  );
  if (
    items.some((item) => item.state !== "pending") ||
    new Set(items.map((item) => item.enrollment_id)).size !== items.length
  ) invalid();
  return { items };
}

async function receive(response: Response): Promise<unknown> {
  if (
    !response.ok &&
    response.headers.get("content-type")?.includes("application/problem+json")
  ) throw await runtimeControlHttpError(response);
  const payload = await readBoundedJson(response, MAX_RESPONSE_BYTES);
  if (!response.ok) {
    // 既存管理APIのbounded説明だけを表示し、raw HTTP bodyは画面へ出さない。
    const body = record(payload);
    throw new Error(
      typeof body.message === "string"
        ? text(body.message, 1024)
        : `Runtime enrollment request failed (HTTP ${response.status}).`,
    );
  }
  return payload;
}

export async function listRuntimeEnrollments(
  workspaceId: string,
  fetchImpl: typeof fetch = fetch,
): Promise<RuntimeEnrollmentListResponse> {
  return parseRuntimeEnrollmentList(
    await receive(
      await fetchImpl(workspaceApiPath(workspaceId, "/runtime-enrollments"), {
        signal: AbortSignal.timeout(15000),
      }),
    ),
    workspaceId,
  );
}

function sameIntent(
  a: RuntimeEnrollmentIntent,
  b: RuntimeEnrollmentIntent,
): boolean {
  return a.requested_at === b.requested_at &&
    a.workspace_id === b.workspace_id &&
    a.workspace_key_id === b.workspace_key_id && a.endpoint === b.endpoint &&
    a.display_name === b.display_name &&
    a.public_bundle.identity_id === b.public_bundle.identity_id &&
    a.public_bundle.public_key === b.public_bundle.public_key;
}

export async function decideRuntimeEnrollment(
  workspaceId: string,
  observed: RuntimeEnrollment,
  decision: RuntimeEnrollmentDecision,
  fetchImpl: typeof fetch = fetch,
): Promise<RuntimeEnrollment> {
  if (
    observed.state !== "pending" ||
    observed.intent.workspace_id !== workspaceId ||
    !["approve", "reject"].includes(decision)
  ) invalid();
  const result = parseRuntimeEnrollment(
    await receive(
      await fetchImpl(
        workspaceApiPath(
          workspaceId,
          `/runtime-enrollments/${
            encodeURIComponent(observed.enrollment_id)
          }/decision`,
        ),
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(
            { decision } satisfies RuntimeEnrollmentDecisionRequest,
          ),
          signal: AbortSignal.timeout(15000),
        },
      ),
    ),
    workspaceId,
  );
  // 応答が別の申請やidentityへすり替わっても成功表示へ進まない。
  if (
    result.enrollment_id !== observed.enrollment_id ||
    !sameIntent(result.intent, observed.intent) ||
    result.state !== (decision === "approve" ? "approved" : "rejected")
  ) invalid();
  return result;
}
