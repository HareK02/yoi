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
  | { kind: "denied" | "rejected" | "unknown"; explanation: string };

// Match repository_access::repository_ssh_endpoint and its DNS host normalization.
export function canonicalSshHostname(hostname: string): string {
  return hostname.trim().replace(/\.+$/, "").replace(
    /[A-Z]/g,
    (letter) => letter.toLowerCase(),
  );
}

export function repositorySshEndpoint(
  uri: string,
): { hostname: string; port: number } | null {
  let host: string;
  let port = 22;
  if (!uri.includes("://")) {
    const colon = uri.indexOf(":");
    if (colon < 0 || colon === uri.length - 1) return null;
    const identity = uri.slice(0, colon);
    const at = identity.lastIndexOf("@");
    if (at < 0) return null;
    host = identity.slice(at + 1);
  } else {
    try {
      const parsed = new URL(uri);
      if (parsed.protocol !== "ssh:" || !parsed.username || parsed.password) {
        return null;
      }
      host = parsed.hostname;
      port = parsed.port ? Number(parsed.port) : 22;
    } catch {
      return null;
    }
  }
  const hostname = canonicalSshHostname(host);
  if (
    port < 1 || hostname.length > 253 ||
    !hostname.split(".").every((label) =>
      /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(label)
    )
  ) return null;
  return { hostname, port };
}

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
    const code = failure.kind === "diagnostic" ? failure.code : null;
    const kind = code === "repository_ssh_manage_secrets_denied"
      ? "denied"
      : code === "repository_ssh_host_key_not_observed" ||
          code === "repository_ssh_connection_test_not_applicable" ||
          code === "repository_ssh_host_key_changed"
      ? "rejected"
      : "unknown";
    return {
      kind,
      explanation: kind === "unknown" &&
          (failure.kind === "diagnostic" || failure.kind === "problem")
        ? `HTTP ${failure.status}: the reason for this SSH operation could not be confirmed.`
        : describeHttpFailure(failure, "SSH connection"),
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
