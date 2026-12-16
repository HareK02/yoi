import type {
  CreateWorkspaceRepositoryRequest,
  CreateWorkspaceRepositoryResponse,
  RepositoryDetailResponse,
  RepositoryListResponse,
  RepositoryLogResponse,
  RepositoryUnregisterBlocker,
  UnregisterWorkspaceRepositoryRequest,
  UnregisterWorkspaceRepositoryResponse,
} from "#lib/generated/repository-api.ts";
import type { DomainFailureDetails } from "#lib/generated/domain-failures.ts";
import {
  type ApiResult,
  readBoundedJson,
  readBoundedText,
  ResponseByteLimitError,
  workspaceApiPath,
} from "#lib/workspace/api/http.ts";
import {
  parseCreateWorkspaceRepositoryResponse,
  parseRepositoryApiError,
  parseRepositoryDetailResponse,
  parseRepositoryListResponse,
  parseRepositoryLogResponse,
} from "#lib/workspace/api/workspace-model.ts";
import { decodeDomainFailureDetails } from "#lib/workspace/failure/domains.ts";
import { failureNotice } from "#lib/workspace/failure/model.ts";
import {
  type FailureReceipt,
  failureRecord,
  parseUnambiguousJson,
  receiveProblem,
} from "#lib/workspace/failure/receive.ts";

export const REPOSITORY_API_MAX_RESPONSE_BYTES = 2 * 1024 * 1024;

export type RepositoryApiResult<T> = ApiResult<T> & {
  /** 公開契約の検証済みreceipt。HTTP statusや復旧判断を説明文から作らない。 */
  receipt?: FailureReceipt<DomainFailureDetails>;
  createRejection?: "denied" | "invalid";
};

export function workspaceRepositoryListPath(workspaceId: string): string {
  return workspaceApiPath(workspaceId, "/repositories");
}

export function workspaceRepositoryDetailPath(
  workspaceId: string,
  repositoryKey: string,
): string {
  return workspaceApiPath(
    workspaceId,
    `/repositories/${encodeURIComponent(repositoryKey)}`,
  );
}

export async function loadWorkspaceRepositoryList(
  fetchFn: typeof fetch,
  workspaceId: string,
): Promise<RepositoryApiResult<RepositoryListResponse>> {
  return repositoryJson(
    fetchFn,
    workspaceRepositoryListPath(workspaceId),
    undefined,
    parseRepositoryListResponse,
  );
}

export async function loadWorkspaceRepositoryDetail(
  fetchFn: typeof fetch,
  workspaceId: string,
  repositoryKey: string,
): Promise<RepositoryApiResult<RepositoryDetailResponse>> {
  return repositoryJson(
    fetchFn,
    workspaceRepositoryDetailPath(workspaceId, repositoryKey),
    undefined,
    parseRepositoryDetailResponse,
  );
}

export async function loadWorkspaceRepositoryLog(
  fetchFn: typeof fetch,
  workspaceId: string,
  repositoryKey: string,
): Promise<RepositoryApiResult<RepositoryLogResponse>> {
  return repositoryJson(
    fetchFn,
    `${workspaceRepositoryDetailPath(workspaceId, repositoryKey)}/log`,
    undefined,
    parseRepositoryLogResponse,
  );
}

export async function createWorkspaceRepository(
  fetchFn: typeof fetch,
  workspaceId: string,
  request: CreateWorkspaceRepositoryRequest,
): Promise<RepositoryApiResult<CreateWorkspaceRepositoryResponse>> {
  return repositoryJson(
    fetchFn,
    workspaceRepositoryListPath(workspaceId),
    {
      method: "POST",
      redirect: "error",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
    },
    (payload, status) => {
      const data = parseCreateWorkspaceRepositoryResponse(payload);
      if (
        status !== (data.replayed ? 200 : 201) ||
        Object.keys(failureRecord(payload)).length !== 3
      ) {
        throw new Error("Inconsistent Repository create response");
      }
      return data;
    },
    readRepositoryJson,
  );
}

export function parseUnregisterWorkspaceRepositoryResponse(
  value: unknown,
): UnregisterWorkspaceRepositoryResponse {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("Invalid unregister response");
  }
  const item = value as Record<string, unknown>;
  const fields = [
    "workspace_id",
    "repository_key",
    "registration_id",
    "operation_key",
    "outcome",
    "blockers",
  ];
  if (Object.keys(item).sort().join() !== fields.sort().join()) {
    throw new Error("Invalid unregister response fields");
  }
  for (
    const field of [
      "workspace_id",
      "repository_key",
      "registration_id",
      "operation_key",
    ]
  ) {
    if (
      typeof item[field] !== "string" || !item[field] ||
      (item[field] as string).length > 128
    ) throw new Error("Invalid unregister identity");
  }
  const outcomes = ["unregistered", "blocked", "conflict"];
  const blockers: RepositoryUnregisterBlocker[] = [
    "ticket_target",
    "merge_request",
    "artifact",
    "workdir",
    "configuration_binding",
    "in_progress_operation",
  ];
  if (
    !outcomes.includes(item.outcome as string) ||
    !Array.isArray(item.blockers) ||
    new Set(item.blockers).size !== item.blockers.length ||
    !item.blockers.every((blocker) => blockers.includes(blocker)) ||
    (item.outcome === "blocked"
      ? item.blockers.length === 0
      : item.blockers.length !== 0)
  ) {
    throw new Error("Invalid unregister outcome");
  }
  return item as UnregisterWorkspaceRepositoryResponse;
}

export type RepositoryUnregisterResult =
  | { kind: "result"; data: UnregisterWorkspaceRepositoryResponse }
  | { kind: "denied" | "rejected" | "unknown" };

// repository_api_rejection と into_repository_api_error の通常の JSON 拒否だけを
// 識別する。Repository Problem の register / lookup は解除の結果ではない。
const repositoryRejections = new Map([
  [400, "Bad Request"],
  [401, "Unauthorized"],
  [403, "Forbidden"],
  [404, "Not Found"],
  [409, "Conflict"],
  [413, "Payload Too Large"],
  [415, "Unsupported Media Type"],
  [422, "Unprocessable Entity"],
]);

function isJson(response: Response): boolean {
  return response.headers.get("content-type")?.split(";")[0].trim()
    .toLowerCase() === "application/json";
}

// 通常画面のキャッシュやリダイレクト先を破壊操作の確認には使わない。
export function inspectUnregisterTarget(
  fetchFn: typeof fetch,
  workspaceId: string,
  repositoryKey: string,
) {
  return repositoryJson(
    fetchFn,
    workspaceRepositoryDetailPath(workspaceId, repositoryKey),
    { cache: "no-store", redirect: "error" },
    parseRepositoryDetailResponse,
    async (response) => {
      if (response.status !== 200) throw new Error();
      return await readRepositoryJson(response);
    },
  );
}

async function readRepositoryJson(response: Response) {
  if (!isJson(response) || response.redirected) throw new Error();
  return parseUnambiguousJson(
    await readBoundedText(response, REPOSITORY_API_MAX_RESPONSE_BYTES),
  );
}

export async function unregisterWorkspaceRepository(
  fetchFn: typeof fetch,
  workspaceId: string,
  repositoryKey: string,
  request: UnregisterWorkspaceRepositoryRequest,
): Promise<RepositoryUnregisterResult> {
  try {
    const response = await fetchFn(
      `${workspaceRepositoryDetailPath(workspaceId, repositoryKey)}/unregister`,
      {
        method: "POST",
        redirect: "error",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(request),
      },
    );
    const body = failureRecord(await readRepositoryJson(response));
    if (response.status === 200) {
      return {
        kind: "result",
        data: parseUnregisterWorkspaceRepositoryResponse(body),
      };
    }
    // 解除に対する通常拒否はこの3項目だけ。空名を含む未知キーも認めない。
    if (
      Object.keys(body).some((k) =>
        k !== "diagnostics" && k !== "error" && k !== "message"
      )
    ) return { kind: "unknown" };
    const error = parseRepositoryApiError(body);
    if (
      error.error === repositoryRejections.get(response.status) &&
      error.diagnostics?.length === 0 && error.message.trim()
    ) {
      return {
        kind: response.status === 401 || response.status === 403
          ? "denied"
          : "rejected",
      };
    }
  } catch {
    // transport、上限超過、受信内容不正はすべて未確定。例外や本文は渡さない。
  }
  return { kind: "unknown" };
}

async function repositoryJson<T>(
  fetchFn: typeof fetch,
  path: string,
  init: RequestInit | undefined,
  parse: (value: unknown, status: number) => T,
  readJson = readBoundedJson,
): Promise<RepositoryApiResult<T>> {
  let stage: "request" | "decode" | "validate" = "request";
  try {
    const response = await fetchFn(path, init);
    if (init?.method === "POST" && response.redirected) throw new Error();
    if (!response.ok) {
      return await repositoryResponseError(response, init?.method === "POST");
    }
    stage = "decode";
    const payload = await readJson(
      response,
      REPOSITORY_API_MAX_RESPONSE_BYTES,
    );
    stage = "validate";
    return { data: parse(payload, response.status), error: null };
  } catch (error) {
    return {
      data: null,
      error: error instanceof ResponseByteLimitError
        ? "Repository API response exceeds its byte limit"
        : stage === "request"
        ? "Repository API request could not be completed"
        : stage === "decode"
        ? "Repository API response could not be decoded as JSON"
        : "Repository API response is invalid",
    };
  }
}

async function repositoryResponseError(
  response: Response,
  allowLegacyCreate: boolean,
): Promise<RepositoryApiResult<never>> {
  const contentType = response.headers.get("content-type")?.split(";")[0]
    .trim().toLowerCase();
  // createの既存preflight/入力拒否はlegacy JSON。Problemの破損や未知versionを
  // legacyへ再解釈せず、list/detailへ不要な旧契約を広げない。
  if (allowLegacyCreate && contentType === "application/json") {
    try {
      const body = failureRecord(await readRepositoryJson(response));
      const legacy = parseRepositoryApiError(body);
      // 実際の拒否形式だけを操作結果に使う。HTTPエラー単独は登録結果の証拠ではない。
      const verified = Object.keys(body).length === 3 &&
        legacy.diagnostics?.length === 0 &&
        legacy.message.trim() &&
        legacy.error === repositoryRejections.get(response.status);
      return {
        data: null,
        error: legacy.message,
        status: response.status,
        createRejection: !verified
          ? undefined
          : response.status === 401 || response.status === 403
          ? "denied"
          : "invalid",
      };
    } catch {
      return {
        data: null,
        error: `Repository API request failed with HTTP ${response.status}`,
        status: response.status,
      };
    }
  }
  const receipt = await receiveProblem(
    response,
    (envelope) =>
      envelope.domain === "repository"
        ? decodeDomainFailureDetails(envelope)
        : { kind: "unsupported" },
  );
  return {
    data: null,
    error: receipt.kind === "http"
      ? `Repository API request failed with HTTP ${response.status}`
      : failureNotice(receipt).explanation,
    status: response.status,
    receipt,
  };
}
