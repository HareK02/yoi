import type {
  Diagnostic,
  DiagnosticSeverity,
  ProfileSettingsResponse,
  UpdateWorkspaceMetadataRequest,
  WorkspaceMetadataMutationResponse,
  WorkspaceMetadataSettingsResponse,
  WorkspaceProfileSourceProvenance,
  WorkspaceProfileSourceSummary,
  WorkspaceProfileSummary,
  WorkspacePublicIdentityBundle,
  WorkspaceSigningIdentityPublic,
  WorkspaceSigningIdentityResponse,
  WorkspaceSigningIdentityState,
} from "#lib/generated/legacy-server-api.ts";
import { readBoundedJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import {
  describeHttpFailure,
  receiveHttpFailure,
} from "#lib/workspace/api/http-failure.ts";
import { parseUnambiguousJson } from "#lib/workspace/failure/receive.ts";
import {
  discardBody,
  readBoundedText,
} from "#lib/workspace/api/response-body.ts";

const MAX_PROFILE_RESPONSE_BYTES = 4 * 1024 * 1024;
const MAX_PROFILE_ERROR_BYTES = 4 * 1024;
const MAX_PROFILE_STRING_BYTES = 1024 * 1024;
const MAX_PROFILE_COLLECTION_ITEMS = 1000;

export class ProfileApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
  ) {
    super(message);
    this.name = "ProfileApiError";
  }
}

type JsonRecord = Record<string, unknown>;

function record(value: unknown, context: string): JsonRecord {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  return value as JsonRecord;
}

function exactKeys(
  value: JsonRecord,
  required: readonly string[],
  optional: readonly string[],
  context: string,
): void {
  const allowed = new Set([...required, ...optional]);
  if (
    required.some((key) => !(key in value)) ||
    Object.keys(value).some((key) => !allowed.has(key))
  ) {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
}

function stringValue(value: unknown, context: string): string {
  return boundedStringValue(value, context, MAX_PROFILE_STRING_BYTES);
}

function boundedStringValue(
  value: unknown,
  context: string,
  maxBytes: number,
): string {
  if (typeof value !== "string") {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  const text = value;
  if (new TextEncoder().encode(text).byteLength > maxBytes) {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  return text;
}

function booleanValue(value: unknown, context: string): boolean {
  if (typeof value !== "boolean") {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  return value;
}

function optionalString(
  value: unknown,
  context: string,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return stringValue(value, context);
}

function optionalBoundedString(
  value: unknown,
  context: string,
  maxBytes: number,
): string | null | undefined {
  if (value === undefined || value === null) return value;
  return boundedStringValue(value, context, maxBytes);
}

function optionalByteCount(
  value: unknown,
  context: string,
): number | null | undefined {
  if (value === undefined || value === null) return value;
  if (!Number.isSafeInteger(value) || (value as number) < 0) {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  return value as number;
}

function arrayValue<T>(
  value: unknown,
  parser: (item: unknown) => T,
  context: string,
): T[] {
  if (!Array.isArray(value) || value.length > MAX_PROFILE_COLLECTION_ITEMS) {
    throw new ProfileApiError(`${context} returned an invalid response.`, 502);
  }
  return value.map(parser);
}

function parseDiagnostic(value: unknown): Diagnostic {
  const item = record(value, "Workspace settings");
  exactKeys(item, ["code", "severity", "message"], [], "Workspace settings");
  const severity = stringValue(item.severity, "Workspace settings");
  if (!(["info", "warning", "error"] as string[]).includes(severity)) {
    throw new ProfileApiError(
      "Workspace settings returned an invalid response.",
      502,
    );
  }
  return {
    code: stringValue(item.code, "Workspace settings"),
    severity: severity as DiagnosticSeverity,
    message: stringValue(item.message, "Workspace settings"),
  };
}

export function parseWorkspaceMetadataSettingsResponse(
  value: unknown,
): WorkspaceMetadataSettingsResponse {
  const item = record(value, "Workspace metadata");
  exactKeys(
    item,
    [
      "workspace_id",
      "display_name",
      "created_at",
      "updated_at",
      "source",
      "diagnostics",
    ],
    [],
    "Workspace metadata",
  );
  return {
    workspace_id: stringValue(item.workspace_id, "Workspace metadata"),
    display_name: stringValue(item.display_name, "Workspace metadata"),
    created_at: stringValue(item.created_at, "Workspace metadata"),
    updated_at: stringValue(item.updated_at, "Workspace metadata"),
    source: stringValue(item.source, "Workspace metadata"),
    diagnostics: arrayValue(
      item.diagnostics,
      parseDiagnostic,
      "Workspace metadata",
    ),
  };
}

export function parseWorkspaceMetadataMutationResponse(
  value: unknown,
): WorkspaceMetadataMutationResponse {
  const item = record(value, "Workspace metadata update");
  exactKeys(
    item,
    ["workspace", "diagnostics"],
    [],
    "Workspace metadata update",
  );
  return {
    workspace: parseWorkspaceMetadataSettingsResponse(item.workspace),
    diagnostics: arrayValue(
      item.diagnostics,
      parseDiagnostic,
      "Workspace metadata update",
    ),
  };
}

function parseWorkspaceProfileSummary(value: unknown): WorkspaceProfileSummary {
  const item = record(value, "Profile catalog");
  exactKeys(
    item,
    [
      "profile_id",
      "selector",
      "label",
      "source_kind",
      "editable",
      "is_default",
      "diagnostics",
    ],
    ["profile_source_id", "description"],
    "Profile catalog",
  );
  return {
    profile_id: stringValue(item.profile_id, "Profile catalog"),
    selector: stringValue(item.selector, "Profile catalog"),
    label: stringValue(item.label, "Profile catalog"),
    source_kind: stringValue(item.source_kind, "Profile catalog"),
    profile_source_id: optionalString(
      item.profile_source_id,
      "Profile catalog",
    ),
    description: optionalString(item.description, "Profile catalog"),
    editable: booleanValue(item.editable, "Profile catalog"),
    is_default: booleanValue(item.is_default, "Profile catalog"),
    diagnostics: arrayValue(
      item.diagnostics,
      parseDiagnostic,
      "Profile catalog",
    ),
  };
}

function parseWorkspaceProfileSourceSummary(
  value: unknown,
): WorkspaceProfileSourceSummary {
  const item = record(value, "Profile source catalog");
  exactKeys(
    item,
    [
      "profile_source_id",
      "display_path",
      "kind",
      "content_type",
      "content_digest",
      "provenance",
      "editable",
      "size_bytes",
      "diagnostics",
    ],
    [],
    "Profile source catalog",
  );
  const provenance = stringValue(item.provenance, "Profile source catalog");
  if (provenance !== "project_profile_source_tree") {
    throw new ProfileApiError(
      "Profile source catalog returned an invalid response.",
      502,
    );
  }
  const sizeBytes = optionalByteCount(
    item.size_bytes,
    "Profile source catalog",
  );
  if (sizeBytes === undefined || sizeBytes === null) {
    throw new ProfileApiError(
      "Profile source catalog returned an invalid response.",
      502,
    );
  }
  return {
    profile_source_id: stringValue(
      item.profile_source_id,
      "Profile source catalog",
    ),
    display_path: stringValue(item.display_path, "Profile source catalog"),
    kind: stringValue(item.kind, "Profile source catalog"),
    content_type: stringValue(item.content_type, "Profile source catalog"),
    content_digest: stringValue(item.content_digest, "Profile source catalog"),
    provenance: provenance as WorkspaceProfileSourceProvenance,
    editable: booleanValue(item.editable, "Profile source catalog"),
    size_bytes: sizeBytes,
    diagnostics: arrayValue(
      item.diagnostics,
      parseDiagnostic,
      "Profile source catalog",
    ),
  };
}

export function parseProfileSettingsResponse(
  value: unknown,
): ProfileSettingsResponse {
  const item = record(value, "Profile settings");
  exactKeys(
    item,
    ["workspace_id", "profiles", "sources", "diagnostics"],
    ["tree_digest", "projection_digest", "default_profile"],
    "Profile settings",
  );
  return {
    workspace_id: stringValue(item.workspace_id, "Profile settings"),
    tree_digest: optionalString(item.tree_digest, "Profile settings"),
    projection_digest: optionalString(
      item.projection_digest,
      "Profile settings",
    ),
    default_profile: optionalString(item.default_profile, "Profile settings"),
    profiles: arrayValue(
      item.profiles,
      parseWorkspaceProfileSummary,
      "Profile settings",
    ),
    sources: arrayValue(
      item.sources,
      parseWorkspaceProfileSourceSummary,
      "Profile settings",
    ),
    diagnostics: arrayValue(
      item.diagnostics,
      parseDiagnostic,
      "Profile settings",
    ),
  };
}

export function parseWorkspaceSigningIdentityResponse(
  value: unknown,
): WorkspaceSigningIdentityResponse {
  const item = record(value, "Workspace signing identity");
  exactKeys(
    item,
    ["identity"],
    ["public_bundle"],
    "Workspace signing identity",
  );
  const identityItem = record(item.identity, "Workspace signing identity");
  exactKeys(
    identityItem,
    ["workspace_id", "key_id", "algorithm", "state", "created_at"],
    ["public_key", "public_key_fingerprint", "provisioned_at"],
    "Workspace signing identity",
  );
  const state = boundedStringValue(
    identityItem.state,
    "Workspace signing identity",
    32,
  );
  if (state !== "pending_provisioning" && state !== "active") {
    throw new ProfileApiError(
      "Workspace signing identity returned an invalid response.",
      502,
    );
  }
  const publicKey = optionalBoundedString(
    identityItem.public_key,
    "Workspace signing identity",
    256,
  );
  const fingerprint = optionalBoundedString(
    identityItem.public_key_fingerprint,
    "Workspace signing identity",
    128,
  );
  const provisionedAt = optionalBoundedString(
    identityItem.provisioned_at,
    "Workspace signing identity",
    128,
  );
  const identity: WorkspaceSigningIdentityPublic = {
    workspace_id: boundedStringValue(
      identityItem.workspace_id,
      "Workspace signing identity",
      128,
    ),
    key_id: boundedStringValue(
      identityItem.key_id,
      "Workspace signing identity",
      128,
    ),
    algorithm: boundedStringValue(
      identityItem.algorithm,
      "Workspace signing identity",
      32,
    ),
    ...(publicKey === undefined || publicKey === null
      ? {}
      : { public_key: publicKey }),
    ...(fingerprint === undefined || fingerprint === null
      ? {}
      : { public_key_fingerprint: fingerprint }),
    state: state as WorkspaceSigningIdentityState,
    created_at: boundedStringValue(
      identityItem.created_at,
      "Workspace signing identity",
      128,
    ),
    ...(provisionedAt === undefined || provisionedAt === null
      ? {}
      : { provisioned_at: provisionedAt }),
  };

  let publicBundle: WorkspacePublicIdentityBundle | undefined;
  if (item.public_bundle !== undefined) {
    const bundle = record(
      item.public_bundle,
      "Workspace public identity bundle",
    );
    exactKeys(
      bundle,
      [
        "workspace_id",
        "backend_url",
        "key_id",
        "algorithm",
        "public_key",
        "public_key_fingerprint",
      ],
      [],
      "Workspace public identity bundle",
    );
    publicBundle = {
      workspace_id: boundedStringValue(
        bundle.workspace_id,
        "Workspace public identity bundle",
        128,
      ),
      backend_url: boundedStringValue(
        bundle.backend_url,
        "Workspace public identity bundle",
        2048,
      ),
      key_id: boundedStringValue(
        bundle.key_id,
        "Workspace public identity bundle",
        128,
      ),
      algorithm: boundedStringValue(
        bundle.algorithm,
        "Workspace public identity bundle",
        32,
      ),
      public_key: boundedStringValue(
        bundle.public_key,
        "Workspace public identity bundle",
        256,
      ),
      public_key_fingerprint: boundedStringValue(
        bundle.public_key_fingerprint,
        "Workspace public identity bundle",
        128,
      ),
    };
  }
  if (
    publicBundle !== undefined &&
    (
      publicBundle.workspace_id !== identity.workspace_id ||
      publicBundle.key_id !== identity.key_id ||
      publicBundle.algorithm !== identity.algorithm ||
      publicBundle.public_key !== identity.public_key ||
      publicBundle.public_key_fingerprint !== identity.public_key_fingerprint
    )
  ) {
    throw new ProfileApiError(
      "Workspace public identity bundle does not match identity metadata.",
      502,
    );
  }
  if (
    (state === "active" &&
      (publicBundle === undefined || identity.public_key === undefined ||
        identity.public_key_fingerprint === undefined ||
        identity.provisioned_at === undefined)) ||
    (state === "pending_provisioning" &&
      (publicBundle !== undefined || identity.public_key !== undefined ||
        identity.public_key_fingerprint !== undefined ||
        identity.provisioned_at !== undefined))
  ) {
    throw new ProfileApiError(
      "Workspace signing identity returned an invalid response.",
      502,
    );
  }
  return {
    identity,
    ...(publicBundle === undefined ? {} : { public_bundle: publicBundle }),
  };
}

async function boundedErrorText(response: Response): Promise<string> {
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (bytes.byteLength > MAX_PROFILE_ERROR_BYTES) return "";
  return new TextDecoder().decode(bytes);
}

async function parseResponse<T>(
  response: Response,
  parser: (value: unknown) => T,
): Promise<T> {
  if (!response.ok) {
    throw new ProfileApiError(
      (await boundedErrorText(response)) || response.statusText,
      response.status,
    );
  }
  return parser(await readBoundedJson(response, MAX_PROFILE_RESPONSE_BYTES));
}

async function parseWorkspaceMetadataResponse<T>(
  response: Response,
  parse: (value: unknown) => T,
): Promise<T> {
  if (!response.ok) {
    const failure = await receiveHttpFailure(response, MAX_PROFILE_ERROR_BYTES);
    throw new ProfileApiError(
      describeHttpFailure(failure, "Workspace settings"),
      failure.status,
    );
  }
  return parse(await readBoundedJson(response, MAX_PROFILE_RESPONSE_BYTES));
}

export async function fetchWorkspaceMetadata(
  workspaceId: string,
): Promise<WorkspaceMetadataSettingsResponse> {
  return await parseWorkspaceMetadataResponse(
    await fetch(`/api/w/${encodeURIComponent(workspaceId)}/settings`),
    parseWorkspaceMetadataSettingsResponse,
  );
}

export async function updateWorkspaceMetadata(
  workspaceId: string,
  request: UpdateWorkspaceMetadataRequest,
): Promise<WorkspaceMetadataMutationResponse> {
  return await parseWorkspaceMetadataResponse(
    await fetch(
      `/api/w/${encodeURIComponent(workspaceId)}/settings`,
      {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(request),
      },
    ),
    parseWorkspaceMetadataMutationResponse,
  );
}

async function readSigningIdentity(
  response: Response,
  workspaceId: string,
): Promise<WorkspaceSigningIdentityResponse> {
  if (
    response.status !== 200 ||
    response.headers.get("content-type")?.split(";")[0]?.trim()
        .toLowerCase() !== "application/json"
  ) {
    await discardBody(response.body);
    throw new ProfileApiError(
      "Workspace signing identity returned an invalid response.",
      response.ok ? 502 : response.status,
    );
  }
  const result = parseWorkspaceSigningIdentityResponse(
    parseUnambiguousJson(
      await readBoundedText(response, MAX_PROFILE_RESPONSE_BYTES),
    ),
  );
  if (result.identity.workspace_id !== workspaceId) {
    throw new ProfileApiError(
      "Workspace signing identity does not match the requested Workspace.",
      502,
    );
  }
  return result;
}

export async function fetchWorkspaceSigningIdentity(
  workspaceId: string,
): Promise<WorkspaceSigningIdentityResponse> {
  return await readSigningIdentity(
    await fetch(workspaceApiPath(workspaceId, "/settings/signing-identity"), {
      redirect: "error",
      cache: "no-store",
    }),
    workspaceId,
  );
}

export function isSigningAccessDenial(status?: number): boolean {
  return status === 401 || status === 403 || status === 404;
}

export type SigningProvisionResult =
  | { kind: "provisioned"; identity: WorkspaceSigningIdentityResponse }
  | { kind: "denied" | "unknown" };

/** Only the original provisioning response can confirm its outcome. */
export async function provisionWorkspaceSigningIdentity(
  workspaceId: string,
): Promise<SigningProvisionResult> {
  try {
    const response = await fetch(
      workspaceApiPath(workspaceId, "/settings/signing-identity/provision"),
      { method: "POST", redirect: "error" },
    );
    if (!response.ok) {
      const failure = await receiveHttpFailure(
        response,
        MAX_PROFILE_ERROR_BYTES,
      );
      // The current signing endpoint's canonical Forbidden response is a
      // pre-provision permission refusal. A bare or malformed 403 is not.
      return {
        kind: failure.status === 403 && failure.kind === "legacy_status"
          ? "denied"
          : "unknown",
      };
    }
    const result = await readSigningIdentity(response, workspaceId);
    return result.identity.state === "active"
      ? { kind: "provisioned", identity: result }
      : { kind: "unknown" };
  } catch {
    return { kind: "unknown" };
  }
}

export async function provisionSigningIdentityForRuntimeSettings(
  workspaceId: string,
): Promise<SigningProvisionResult["kind"]> {
  return (await provisionWorkspaceSigningIdentity(workspaceId)).kind;
}

export async function fetchProfileSettings(
  workspaceId: string,
): Promise<ProfileSettingsResponse> {
  return await parseResponse(
    await fetch(`/api/w/${encodeURIComponent(workspaceId)}/settings/profiles`),
    parseProfileSettingsResponse,
  );
}
