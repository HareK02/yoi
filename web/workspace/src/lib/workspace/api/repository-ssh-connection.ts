import type { RepositorySshHostTrustConfirmation } from "#lib/generated/repository-api.ts";
import { parseUnambiguousJson } from "../failure/receive.ts";
import { describeHttpFailure, receiveHttpFailure } from "./http-failure.ts";
import {
  discardBody,
  readBoundedText,
  ResponseByteLimitError,
  ResponseReadTimeout,
} from "./response-body.ts";

const RESPONSE_LIMIT = 64 * 1024;
const RESPONSE_TIMEOUT_MS = 30_000;
const CONFIRMATION_FIELDS = [
  "operation_id",
  "workspace_id",
  "repository_key",
  "runtime_id",
  "host_trust_id",
  "hostname",
  "port",
  "host_key",
  "fingerprint",
] as const satisfies readonly (keyof RepositorySshHostTrustConfirmation)[];

export type SshConnectionResult<T> =
  | { kind: "confirmed"; value: T }
  | { kind: "rejected" | "unknown"; explanation: string };

// Return only a diagnostic, never fields from an uncorrelated receipt.
export function matchSshTrustConfirmation(
  value: unknown,
  expected: RepositorySshHostTrustConfirmation,
): SshConnectionResult<undefined> {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return invalidResponse();
  }
  const receipt = value as Record<string, unknown>;
  if (
    Object.keys(receipt).length !== CONFIRMATION_FIELDS.length ||
    !CONFIRMATION_FIELDS.every((key) =>
      Object.hasOwn(receipt, key) &&
      typeof receipt[key] === typeof expected[key]
    )
  ) {
    return invalidResponse();
  }
  if (!CONFIRMATION_FIELDS.every((key) => receipt[key] === expected[key])) {
    return {
      kind: "unknown",
      explanation: "Response did not match the confirmation request.",
    };
  }
  return { kind: "confirmed", value: undefined };
}

function invalidResponse(): SshConnectionResult<never> {
  return { kind: "unknown", explanation: "Response is invalid." };
}

export async function requestSshConnection<T>(
  path: string,
  method: "POST" | "PUT",
  body: unknown,
  decode: (value: unknown) => SshConnectionResult<T>,
): Promise<SshConnectionResult<T>> {
  let response: Response;
  try {
    response = await fetch(path, {
      method,
      headers: {
        accept: "application/json",
        "content-type": "application/json",
      },
      body: JSON.stringify(body),
      redirect: "error",
      signal: AbortSignal.timeout(RESPONSE_TIMEOUT_MS),
    });
  } catch {
    return { kind: "unknown", explanation: "No response was received." };
  }
  if (!response.ok) {
    const failure = await receiveHttpFailure(response, RESPONSE_LIMIT);
    const rejected = failure.kind === "legacy_status" ||
      (failure.kind === "diagnostic" && [
        "repository_ssh_host_key_not_observed",
        "repository_ssh_connection_test_not_applicable",
        "host_authorization_denied",
      ].includes(failure.code));
    return {
      kind: rejected ? "rejected" : "unknown",
      explanation: describeHttpFailure(failure, "SSH connection"),
    };
  }
  if (
    response.status !== 200 ||
    response.headers.get("content-type")?.split(";")[0]?.trim()
        .toLowerCase() !== "application/json"
  ) {
    await discardBody(response.body);
    return invalidResponse();
  }
  let text: string;
  try {
    text = await readBoundedText(response, RESPONSE_LIMIT, RESPONSE_TIMEOUT_MS);
  } catch (error) {
    return {
      kind: "unknown",
      explanation: error instanceof ResponseByteLimitError
        ? "Response exceeds its byte limit."
        : error instanceof ResponseReadTimeout
        ? "Response body timed out."
        : "Response body could not be read completely.",
    };
  }
  try {
    return decode(parseUnambiguousJson(text));
  } catch {
    return invalidResponse();
  }
}
