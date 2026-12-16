// Serverのauth_error → ApiError → RepositoryApiError。診断や本文は返さず、
// 存在の有無を含む個別の理由を同じ拒否に畳む。未知の契約では確定しない。
export type AuthEvidence =
  | "unknown"
  | "rejected"
  | "session-changed"
  | "recent-auth"
  | "saved";

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function authEvidence(
  path: string,
  status: number,
  body: unknown,
  method: string,
): AuthEvidence {
  if (
    method !== "POST" || !record(body) || Object.keys(body).length !== 3 ||
    typeof body.message !== "string" || !body.message.trim() ||
    !Array.isArray(body.diagnostics)
  ) return "unknown";

  const registration = path === "/api/auth/passkeys/registration/complete";
  const addition = path === "/api/auth/passkeys/addition/complete";
  const activation = path === "/api/auth/activation/complete";
  const redemption = path === "/api/auth/passkeys/addition-code/complete";
  const enrollment = registration || addition || activation || redemption;
  const login = path === "/api/auth/passkeys/login/complete";
  const issuing = path === "/api/auth/passkeys/addition-code";
  const device = path === "/api/auth/device-login/approve";

  // enrollment_response の専用500だけが鍵の保存を保証する。
  if (body.diagnostics.length === 0) {
    if (
      enrollment && status === 500 &&
      body.error === "passkey_saved_session_unconfirmed"
    ) return "saved";
    if (
      device && status === 401 && body.error === "Unauthorized" &&
      body.message === "request requires a browser session or Bearer API token"
    ) return "session-changed";
    return "unknown";
  }
  const [diagnostic] = body.diagnostics;
  if (
    body.diagnostics.length !== 1 || !record(diagnostic) ||
    Object.keys(diagnostic).length !== 3 ||
    diagnostic.severity !== "error" || typeof diagnostic.code !== "string" ||
    typeof diagnostic.message !== "string" || !diagnostic.message.trim() ||
    body.message !== `${diagnostic.code}: ${diagnostic.message}`
  ) return "unknown";

  const code = diagnostic.code;
  const owner = addition || path === "/api/auth/passkeys/addition/options" ||
    issuing || path === "/api/auth/passkeys/addition-code/revoke";
  if (
    owner && status === 403 && body.error === "Forbidden" &&
    code === "auth_required"
  ) return "session-changed";
  if (status !== 400 || body.error !== "Bad Request") return "unknown";
  if (owner && code === "passkey_activation_required") return "rejected";
  if (
    path === "/api/auth/passkeys/registration/options" &&
    code === "invalid_handle"
  ) return "rejected";
  if (issuing && code === "passkey_recent_authentication_required") {
    return "recent-auth";
  }
  if (
    ((owner && !addition) || redemption ||
      path === "/api/auth/passkeys/addition-code/options") &&
    code === "passkey_authentication_changed"
  ) return "session-changed";
  if (enrollment && code === "passkey_registration_binding_mismatch") {
    return "session-changed";
  }
  if (
    (login || enrollment) &&
    [
      "invalid_passkey_challenge",
      "expired_passkey_challenge",
      "webauthn_origin_mismatch",
    ].includes(code)
  ) return "rejected";
  if (
    enrollment &&
    ["webauthn_registration_verification_failed", "passkey_target_mismatch"]
      .includes(code)
  ) return "rejected";
  if (
    login &&
    [
      "webauthn_login_verification_failed",
      "unknown_passkey_credential",
      "unknown_auth_user",
      "passkey_user_mismatch",
      "passkey_activation_required",
      "invalid_webauthn_credential_id",
    ].includes(code)
  ) return "rejected";
  if (
    (registration || path === "/api/auth/passkeys/registration/options") &&
    code === "auth_handle_exists"
  ) return "rejected";
  if (
    (activation || path === "/api/auth/activation/options") &&
    code === "activation_code_invalid"
  ) return "rejected";
  if (
    (redemption || path === "/api/auth/passkeys/addition-code/options") &&
    code === "passkey_addition_code_invalid"
  ) return "rejected";
  if (
    device &&
    [
      "unknown_device_login_code",
      "expired_device_login",
      "device_login_already_used",
    ].includes(code)
  ) return "rejected";
  return "unknown";
}
