import type {
  DeviceLoginApproveRequest,
  PasskeyAdditionOptionsRequest,
  PasskeyAdditionResultRequest,
  PasskeyLoginCompleteRequest,
  PasskeyLoginOptionsRequest,
  PasskeyRegistrationCompleteRequest,
  PasskeyRegistrationOptionsRequest,
} from "#lib/generated/auth-api.ts";
import {
  authenticationCredentialToJson,
  AuthPayloadError,
  type DeviceApprovalResponse,
  normalizeActivationHandle,
  parseAdditionResult,
  parseAuthUserResponse,
  parseDeviceApprovalResponse,
  parseLogoutResponse,
  parsePasskeyList,
  parseWhoamiResponse,
  type PasskeyUserResponse,
  prepareLoginOptions,
  prepareRegistrationOptions,
  registrationCredentialToJson,
  type WhoamiResponse,
} from "#lib/workspace/auth/model.ts";

import {
  authCheckpoint,
  AuthOperationError,
  type AuthStage,
  classifyAuthFailure,
  expectedAuthSession,
  recordAdditionAttempt,
} from "./operation.ts";

import { type AuthEvidence, authEvidence } from "./response.ts";

export class AuthRequestError extends Error {
  constructor(
    readonly status: number,
    readonly evidence: AuthEvidence = "unknown",
  ) {
    super(`Auth request failed (${status}).`);
  }
}

class AuthResponseError extends Error {}

const MAX_AUTH_RESPONSE_BYTES = 256 * 1024;

export async function readBoundedAuthResponseJson(
  response: Response,
): Promise<unknown> {
  const contentLength = response.headers.get("content-length");
  if (contentLength !== null) {
    const parsed = Number(contentLength);
    if (
      !/^\d+$/.test(contentLength) || !Number.isSafeInteger(parsed) ||
      parsed > MAX_AUTH_RESPONSE_BYTES
    ) {
      await response.body?.cancel();
      throw new AuthResponseError(
        "Invalid auth response: response body exceeds the size limit.",
      );
    }
  }
  if (response.body === null) {
    throw new AuthResponseError(
      "Invalid auth response: response body is missing.",
    );
  }

  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > MAX_AUTH_RESPONSE_BYTES) {
        await reader.cancel();
        throw new AuthResponseError(
          "Invalid auth response: response body exceeds the size limit.",
        );
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }

  if (
    contentLength !== null && !response.headers.has("content-encoding") &&
    Number(contentLength) !== totalBytes
  ) {
    throw new AuthResponseError("Invalid auth response length.");
  }
  const bytes = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return JSON.parse(
      new TextDecoder("utf-8", { fatal: true }).decode(bytes),
    ) as unknown;
  } catch {
    throw new AuthResponseError(
      "Invalid auth response: response body is not valid JSON.",
    );
  }
}

export async function readAuthJson(
  path: string,
  response: Response,
  method = "POST",
): Promise<unknown> {
  const { status } = response;
  let value: unknown;
  try {
    if (
      !/^application\/json(?:\s*;\s*charset=utf-8)?$/i.test(
        response.headers.get("content-type") ?? "",
      )
    ) {
      await response.body?.cancel();
      throw new AuthResponseError();
    }
    value = await readBoundedAuthResponseJson(response);
  } catch {
    // 読取り中の例外にも本文が含まれ得る。statusは診断用で、拒否の根拠ではない。
    throw new AuthRequestError(status);
  }
  if (status !== 200) {
    throw new AuthRequestError(
      status,
      authEvidence(path, status, value, method),
    );
  }
  return value;
}

async function requestJson(path: string, init?: RequestInit): Promise<unknown> {
  const response = await fetch(path, {
    credentials: "same-origin",
    mode: "same-origin",
    redirect: "error",
    cache: "no-store",
    ...init,
    headers: {
      "content-type": "application/json",
      ...(init?.headers ?? {}),
    },
  });
  return await readAuthJson(path, response, init?.method ?? "GET");
}

export async function loadWhoami(
  signal?: AbortSignal,
): Promise<WhoamiResponse> {
  return parseWhoamiResponse(await requestJson("/api/auth/whoami", { signal }));
}

export async function logout(signal?: AbortSignal): Promise<void> {
  parseLogoutResponse(
    await requestJson("/api/auth/logout", {
      method: "POST",
      body: "{}",
      signal,
    }),
  );
}

export async function registerPasskey(
  handle: string,
  displayName?: string,
  signal?: AbortSignal,
): Promise<PasskeyUserResponse> {
  const optionsRequest: PasskeyRegistrationOptionsRequest = {
    handle,
    display_name: displayName ?? null,
    browser_origin: window.location.origin,
  };
  return await createPasskey("registration", optionsRequest, signal);
}

export async function addPasskey(
  signal?: AbortSignal,
): Promise<PasskeyUserResponse> {
  const expected = expectedAuthSession(signal) ?? await loadWhoami(signal);
  if (!expected.actor || !expected.authentication_reference) {
    throw new AuthOperationError(
      "session-check",
      "session-changed",
      "not-sent",
    );
  }
  const optionsRequest: PasskeyAdditionOptionsRequest = {
    expected_user_id: expected.actor.user_id,
    expected_account_id: expected.actor.account_id,
    expected_authentication_reference: expected.authentication_reference,
    browser_origin: window.location.origin,
  };
  return await createPasskey("addition", optionsRequest, signal);
}

async function createPasskey(
  purpose: "registration" | "addition",
  optionsRequest:
    | PasskeyRegistrationOptionsRequest
    | PasskeyAdditionOptionsRequest,
  signal?: AbortSignal,
): Promise<PasskeyUserResponse> {
  let stage: AuthStage = "options";
  let sent = false;
  try {
    await authCheckpoint(signal, stage);
    const options = await requestJson(`/api/auth/passkeys/${purpose}/options`, {
      method: "POST",
      body: JSON.stringify(optionsRequest),
      signal,
    });
    const publicKey = prepareRegistrationOptions(options);
    const challengeId = (options as { challenge_id: string }).challenge_id;
    stage = "authenticator";
    await authCheckpoint(signal, stage);
    if (typeof navigator.credentials?.create !== "function") {
      throw new DOMException("", "NotSupportedError");
    }
    const credential = await navigator.credentials.create({
      signal,
      publicKey,
    });
    if (!credential) throw new DOMException("", "NotAllowedError");
    signal?.throwIfAborted();
    stage = "conversion";
    await authCheckpoint(signal, stage);
    const completeRequest: PasskeyRegistrationCompleteRequest = {
      challenge_id: challengeId,
      credential: registrationCredentialToJson(credential),
    };
    stage = "before-complete";
    await authCheckpoint(signal, stage);
    stage = "complete";
    await authCheckpoint(signal, stage);
    if (purpose === "addition") {
      const expected = optionsRequest as PasskeyAdditionOptionsRequest;
      recordAdditionAttempt(signal, {
        challenge_id: challengeId,
        expected_user_id: expected.expected_user_id,
        expected_account_id: expected.expected_account_id,
        expected_authentication_reference:
          expected.expected_authentication_reference,
      });
    }
    sent = true;
    const result = parseAuthUserResponse(
      await requestJson(`/api/auth/passkeys/${purpose}/complete`, {
        method: "POST",
        body: JSON.stringify(completeRequest),
        signal,
      }),
    );
    // DTOが正しくても、別の対象への応答は元の保存の証拠にならない。
    const matches = "handle" in optionsRequest
      ? result.user.handle === normalizeActivationHandle(optionsRequest.handle)
      : result.user.user_id === optionsRequest.expected_user_id &&
        result.user.account_id === optionsRequest.expected_account_id;
    if (!matches) throw new AuthResponseError();
    signal?.throwIfAborted();
    return result;
  } catch (error) {
    throw passkeyFailure(error, stage, sent);
  }
}

function passkeyFailure(
  error: unknown,
  stage: AuthStage,
  sent: boolean,
): AuthOperationError {
  if (error instanceof AuthRequestError) {
    const { evidence, status } = error;
    if (sent && evidence === "saved") {
      return new AuthOperationError(
        stage,
        "session-unconfirmed",
        "saved-session-unconfirmed",
        status,
      );
    }
    const rejected = evidence === "rejected" || evidence === "session-changed";
    return new AuthOperationError(
      stage,
      rejected ? evidence : status >= 500 ? "transport" : "invalid-response",
      !sent ? "not-sent" : rejected ? "rejected" : "unknown",
      status,
    );
  }
  if (
    error instanceof AuthResponseError || error instanceof AuthPayloadError
  ) {
    return new AuthOperationError(
      stage,
      stage === "conversion" ? "conversion" : "invalid-response",
      sent ? "unknown" : "not-sent",
    );
  }
  return classifyAuthFailure(error, stage, sent);
}

export async function loginWithPasskey(
  signal?: AbortSignal,
): Promise<PasskeyUserResponse> {
  return await authenticateWithPasskey({
    browser_origin: window.location.origin,
  }, signal);
}

async function authenticateWithPasskey(
  optionsRequest: PasskeyLoginOptionsRequest,
  signal?: AbortSignal,
): Promise<PasskeyUserResponse> {
  let stage: AuthStage = "options";
  let sent = false;
  try {
    await authCheckpoint(signal, stage);
    const options = await requestJson("/api/auth/passkeys/login/options", {
      method: "POST",
      body: JSON.stringify(optionsRequest),
      signal,
    });
    const publicKey = prepareLoginOptions(options);
    const challengeId = (options as { challenge_id: string }).challenge_id;
    stage = "authenticator";
    await authCheckpoint(signal, stage);
    if (typeof navigator.credentials?.get !== "function") {
      throw new DOMException("", "NotSupportedError");
    }
    const credential = await navigator.credentials.get({ signal, publicKey });
    if (!credential) throw new DOMException("", "NotAllowedError");
    signal?.throwIfAborted();
    stage = "conversion";
    await authCheckpoint(signal, stage);
    const completeRequest: PasskeyLoginCompleteRequest = {
      challenge_id: challengeId,
      credential: authenticationCredentialToJson(credential),
    };
    stage = "before-complete";
    await authCheckpoint(signal, stage);
    stage = "complete";
    await authCheckpoint(signal, stage);
    sent = true;
    const result = parseAuthUserResponse(
      await requestJson("/api/auth/passkeys/login/complete", {
        method: "POST",
        body: JSON.stringify(completeRequest),
        signal,
      }),
    );
    signal?.throwIfAborted();
    return result;
  } catch (error) {
    throw passkeyFailure(error, stage, sent);
  }
}

export async function approveDeviceLogin(
  userCode: string,
  signal?: AbortSignal,
): Promise<DeviceApprovalResponse> {
  await authCheckpoint(signal, "before-complete");
  const request: DeviceLoginApproveRequest = { user_code: userCode };
  return parseDeviceApprovalResponse(
    await requestJson("/api/auth/device-login/approve", {
      method: "POST",
      body: JSON.stringify(request),
      signal,
    }),
  );
}

export async function loadPasskeys(signal?: AbortSignal) {
  return parsePasskeyList(await requestJson("/api/auth/passkeys", { signal }));
}
export async function readAdditionResult(
  request: PasskeyAdditionResultRequest,
  signal?: AbortSignal,
) {
  return parseAdditionResult(
    await requestJson("/api/auth/passkeys/addition/result", {
      method: "POST",
      body: JSON.stringify(request),
      signal,
    }),
  );
}
