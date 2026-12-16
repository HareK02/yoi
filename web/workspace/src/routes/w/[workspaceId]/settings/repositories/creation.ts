import type { CreateWorkspaceRepositoryResponse } from "#lib/generated/repository-api.ts";
import type { RepositoryApiResult } from "#lib/workspace/api/repositories.ts";

export type Creation = {
  authentication: string;
  key: string;
  kind:
    | "pending"
    | "created"
    | "existing"
    | "invalid"
    | "conflict"
    | "denied"
    | "unknown";
};

// 不正応答・応答喪失と、当該登録の正式な拒否を分ける。説明文は表示にも判定にも使わない。
export function creationOutcome(
  workspace: string,
  key: string,
  { data, status, receipt, legacyCreateError }: RepositoryApiResult<
    CreateWorkspaceRepositoryResponse
  >,
): Exclude<Creation["kind"], "pending"> {
  if (data?.workspace_id === workspace && data.repository_key === key) {
    return data.replayed ? "existing" : "created";
  }
  if (legacyCreateError) {
    if (status === 400 || status === 422) return "invalid";
    if (status === 401 || status === 403) return "denied";
  }
  if (status === 409 && receipt?.kind === "problem") {
    const details = receipt.problem.yoi_failure.details;
    if (
      "operation" in details && details.operation === "register" &&
      details.reason === "registration_intent_conflict"
    ) return "conflict";
  }
  return "unknown";
}
