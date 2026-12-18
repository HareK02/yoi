import { FAILURE_LIMITS } from "#lib/generated/error-contract.ts";
import { decodeDomainFailureDetails } from "../failure/domains.ts";
import {
  decodeProblem,
  failureRecord,
  parseUnambiguousJson,
} from "../failure/receive.ts";
import {
  discardBody,
  readBoundedText,
  ResponseByteLimitError,
  ResponseReadTimeout,
  ResponseTextDecodeError,
} from "./response-body.ts";

// Keep only closed cause identities. Even a well-formed public Problem can
// contain free text, resource references and diagnostics outside this view.
export type HttpFailure =
  & {
    status: number;
    discardFailed?: boolean;
  }
  & (
    | { kind: "problem"; domain: string; reason: string; correlation?: string }
    | { kind: "legacy_status" }
    | { kind: "diagnostic"; code: keyof typeof diagnostics }
    | {
      kind:
        | "unsupported"
        | "invalid"
        | "too_large"
        | "read_failed"
        | "invalid_utf8"
        | "invalid_json"
        | "other_media";
    }
  );

// ApiError and RepositoryApiError both expose the single-diagnostic form
// on Ticket routes. Never choose a cause by position among several entries.
const diagnostics = {
  invalid_handle: [400, "The account handle is invalid"],
  ticket_not_found: [404, "Ticket not found"],
  ticket_ambiguous: [409, "The Ticket reference matches multiple Tickets"],
  ticket_locked: [409, "The Ticket is locked"],
  ticket_conflict: [409, "The Ticket request conflicts with the current state"],
  invalid_ticket_request: [400, "The Ticket request is invalid"],
  ticket_backend_error: [
    500,
    "The Ticket service encountered an internal error",
  ],
  ticket_post_preimage_unavailable: [
    500,
    "The Ticket could not be read before editing; this edit was not attempted",
  ],
  ticket_post_projection_unavailable: [
    [403, 500],
    "The edit transaction succeeded, but Ticket detail could not be displayed. Read the current post; do not edit again to verify",
  ],
  repository_ssh_manage_secrets_denied: [
    403,
    "Current Workspace permission to manage repository secrets is required",
  ],
  repository_ssh_host_key_changed: [
    409,
    "SSH host trust changed after the connection test",
  ],
  repository_ssh_host_key_not_observed: [
    400,
    "The target Runtime did not present the required SSH host key",
  ],
  repository_ssh_connection_test_not_applicable: [
    400,
    "The Repository does not use an SSH source",
  ],
  workspace_worker_retention_removal_conflict: [
    409,
    "Pin state was not changed because Worker removal blocks the update",
  ],
  host_authorization_denied: [403, "Permission denied"],
  host_authorization_unconfirmed: [503, "Authorization could not be confirmed"],
  invalid_merge_request_limit: [400, "The Merge Request page size is invalid"],
  invalid_merge_request_state: [
    400,
    "The Merge Request state filter is invalid",
  ],
  worker_source_required: [400, "This filter requires an authenticated Worker"],
} as const;

function diagnostic(text: string, status: number): HttpFailure {
  const raw = failureRecord(parseUnambiguousJson(text));
  if (
    typeof raw.error !== "string" || typeof raw.message !== "string" ||
    !Array.isArray(raw.diagnostics) || raw.diagnostics.length > 1 ||
    Object.keys(raw).some((key) =>
      !["error", "message", "diagnostics"].includes(key)
    )
  ) return { status, kind: "unsupported" };
  // Some legacy errors carry no machine cause. Recognize the envelope without
  // inferring an operation outcome from it.
  if (raw.diagnostics.length === 0) {
    const matches = (status === 403 && raw.error === "Forbidden") ||
      (status === 409 && raw.error === "Conflict") ||
      (status === 404 && raw.error === "Not Found");
    return {
      status,
      kind: matches && raw.message.trim() ? "legacy_status" : "unsupported",
    };
  }
  const item = failureRecord(raw.diagnostics[0]);
  if (
    item.severity !== "error" || typeof item.message !== "string" ||
    Object.keys(item).some((key) =>
      !["code", "message", "severity"].includes(key)
    ) ||
    typeof item.code !== "string" || !Object.hasOwn(diagnostics, item.code)
  ) return { status, kind: "unsupported" };
  const code = item.code as keyof typeof diagnostics;
  // RepositoryApiError and ApiError emit the canonical error field for
  // these closed codes. A contradictory envelope is not a rejection.
  const canonical: Record<number, string> = {
    400: "Bad Request",
    403: "Forbidden",
    404: "Not Found",
    409: "Conflict",
    500: "Internal Server Error",
    503: "Service Unavailable",
  };
  const expectedStatus = diagnostics[code][0];
  const statusMatches = typeof expectedStatus === "number"
    ? status === expectedStatus
    : expectedStatus.some((expected) => status === expected);
  return statusMatches && raw.error === canonical[status] &&
      raw.message.trim() !== "" && item.message.trim() !== ""
    ? { status, kind: "diagnostic", code }
    : { status, kind: "invalid" };
}

function problem(text: string, status: number, type: string): HttpFailure {
  const decoded = decodeProblem(text, status, type, decodeDomainFailureDetails);
  if (decoded.kind !== "problem") {
    return {
      status,
      kind: decoded.kind === "unsupported" ? "unsupported" : "invalid",
    };
  }
  const { domain, reason, context } = decoded.problem.yoi_failure;
  // Browser support references are UUIDs. Never forward arbitrary identifier
  // strings, instance URLs, operation refs, or values from unknown contracts.
  const correlation = context.correlation;
  return {
    status,
    kind: "problem",
    domain,
    reason,
    ...(correlation &&
        /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/i.test(correlation)
      ? { correlation }
      : {}),
  };
}

export async function receiveHttpFailure(
  response: Response,
  maxBytes?: number,
): Promise<HttpFailure> {
  const { status } = response;
  const type = response.headers.get("content-type")?.split(";")[0]?.trim()
    .toLowerCase();
  if (type !== "application/json" && type !== "application/problem+json") {
    const discarded = await discardBody(response.body);
    return {
      status,
      kind: "other_media",
      ...(!discarded ? { discardFailed: true } : {}),
    };
  }
  let text: string;
  try {
    text = await readBoundedText(
      response,
      Math.min(maxBytes ?? FAILURE_LIMITS.bytes, FAILURE_LIMITS.bytes),
      5000,
    );
  } catch (error) {
    if (
      error instanceof ResponseByteLimitError ||
      error instanceof ResponseReadTimeout
    ) {
      return {
        status,
        kind: error instanceof ResponseByteLimitError
          ? "too_large"
          : "read_failed",
        ...(error.discardFailed ? { discardFailed: true } : {}),
      };
    }
    return {
      status,
      kind: error instanceof ResponseTextDecodeError
        ? "invalid_utf8"
        : "read_failed",
    };
  }
  try {
    return type === "application/problem+json"
      ? problem(text, status, type)
      : diagnostic(text, status);
  } catch (error) {
    return {
      status,
      kind: error instanceof SyntaxError ? "invalid_json" : "invalid",
    };
  }
}

function describe(failure: HttpFailure): string {
  switch (failure.kind) {
    case "problem":
      return `${failure.domain.replaceAll("_", " ")}: ${
        failure.reason.replaceAll("_", " ")
      }`;
    case "diagnostic":
      return diagnostics[failure.code][1];
    case "too_large":
      return "Error body exceeds its byte limit";
    case "read_failed":
      return "Error body could not be received";
    case "invalid_utf8":
      return "Error body is not valid UTF-8";
    case "invalid_json":
      return "Error body is not valid JSON";
    case "invalid":
      return "Invalid error response";
    case "unsupported":
      return "Unsupported error response";
    case "legacy_status":
      return "No additional cause supplied";
    case "other_media":
      return "Unexpected error response format";
  }
}

export function describeHttpFailure(
  failure: HttpFailure,
  label = "Workspace API",
): string {
  return `${label} request failed with HTTP ${failure.status}: ${
    describe(failure)
  }.${failure.discardFailed ? " Body discard failed." : ""}`;
}

export class HttpResponseError extends Error {
  readonly status: number;
  constructor(readonly failure: HttpFailure) {
    super(describeHttpFailure(failure));
    this.status = failure.status;
  }
}
