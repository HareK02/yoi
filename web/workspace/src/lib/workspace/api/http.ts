import { SKILL_API_LIMITS } from "#lib/generated/skill-api.ts";
import type {
  SkillCatalogResponse,
  SkillDetailResponse,
} from "#lib/generated/skill-api.ts";
import {
  parseSkillCatalogResponse,
  parseSkillDetailResponse,
  SkillApiContractError,
} from "#lib/workspace/skills/api.ts";

export type ApiResult<T> = {
  data: T | null;
  error: string | null;
  /** HTTP failure status, when a response was received; absent for local/transport failures. */
  status?: number;
  skillFailure?: { code: string; treeDigest: string };
};

export type { SkillCatalogResponse, SkillDetailResponse };

export type JsonLoadPolicy = {
  diagnosticLabel: string;
  maxResponseBytes: number;
  /** Only explicitly trusted validator errors may expose bounded field diagnostics. */
  describeValidationError?: (error: unknown) => string | undefined;
};

const SKILL_API_LOAD_POLICY: JsonLoadPolicy = {
  diagnosticLabel: "Skill API",
  maxResponseBytes: SKILL_API_LIMITS.maxResponseBytes,
};

// エラー本文の説明は表示せず、既知の原因と同じ応答のツリー識別子だけを返す。
async function readSkillFailure(
  response: Response,
): Promise<ApiResult<never>["skillFailure"]> {
  if (
    response.headers.get("content-type")?.split(";")[0]?.trim()
      .toLowerCase() !== "application/json"
  ) {
    await response.body?.cancel();
    return;
  }
  const value = await readBoundedJson(response, 4096);
  if (
    !value || typeof value !== "object" || !("diagnostics" in value) ||
    !Array.isArray(value.diagnostics) || value.diagnostics.length !== 2
  ) return;
  const [cause, tree] = value.diagnostics;
  if (
    cause?.severity !== "error" || tree?.severity !== "info" ||
    tree.code !== "skill_tree_digest" || typeof tree.message !== "string" ||
    !/^sha256:[a-f0-9]{64}$/.test(tree.message)
  ) return;
  const code = cause.code;
  if (
    (response.status === 502 &&
      [
        "skill_evaluation_failed",
        "skill_projection_missing",
        "skill_projection_invalid",
      ].includes(code)) ||
    (response.status === 404 && code === "skill_not_found") ||
    (response.status === 400 && code === "invalid_skill")
  ) {
    return { code, treeDigest: tree.message };
  }
}

export class ResponseByteLimitError extends Error {}
export class ResponseTextDecodeError extends Error {}

function normalizePath(path: string): string {
  if (!path || path === "/") return "";
  return path.startsWith("/") ? path : `/${path}`;
}

export function workspaceRoute(workspaceId: string, path = ""): string {
  return `/w/${encodeURIComponent(workspaceId)}${normalizePath(path)}`;
}

export function workspaceApiPath(workspaceId: string, path = ""): string {
  return `/api/w/${encodeURIComponent(workspaceId)}${normalizePath(path)}`;
}

export function workspaceSkillCatalogPath(workspaceId: string): string {
  return workspaceApiPath(workspaceId, "/skills");
}

export function workspaceSkillDetailPath(
  workspaceId: string,
  name: string,
): string {
  return workspaceApiPath(workspaceId, `/skills/${encodeURIComponent(name)}`);
}

export function workspaceSkillActivationPath(
  workspaceId: string,
  name: string,
): string {
  return workspaceApiPath(
    workspaceId,
    `/skills/${encodeURIComponent(name)}/activate`,
  );
}

export async function loadWorkspaceSkillCatalog(
  fetchFn: typeof fetch,
  workspaceId: string,
): Promise<ApiResult<SkillCatalogResponse>> {
  return loadJson<SkillCatalogResponse>(
    fetchFn,
    workspaceSkillCatalogPath(workspaceId),
    undefined,
    parseSkillCatalogResponse,
    SKILL_API_LOAD_POLICY,
  );
}

export async function loadWorkspaceSkillDetail(
  fetchFn: typeof fetch,
  workspaceId: string,
  name: string,
): Promise<ApiResult<SkillDetailResponse>> {
  return loadJson<SkillDetailResponse>(
    fetchFn,
    workspaceSkillDetailPath(workspaceId, name),
    undefined,
    parseSkillDetailResponse,
    SKILL_API_LOAD_POLICY,
  );
}

export async function loadJson<T>(
  fetchFn: typeof fetch,
  path: string,
  init?: RequestInit,
  parse: (value: unknown) => T = (value) => value as T,
  policy?: JsonLoadPolicy,
): Promise<ApiResult<T>> {
  let stage: "request" | "decode" | "validate" = "request";
  try {
    const response = await fetchFn(path, init);
    if (!response.ok) {
      if (policy) {
        const skillFailure = policy === SKILL_API_LOAD_POLICY
          ? await readSkillFailure(response).catch(() => undefined)
          : await response.body?.cancel();
        return {
          ...(skillFailure ? { skillFailure } : {}),
          data: null,
          status: response.status,
          error:
            `${policy.diagnosticLabel} request failed with HTTP ${response.status}`,
        };
      }
      const text = await response.text();
      return {
        data: null,
        status: response.status,
        error: text || `${path} request failed (${response.status})`,
      };
    }
    stage = "decode";
    const payload: unknown = policy
      ? await readBoundedJson(response, policy.maxResponseBytes)
      : await response.json();
    stage = "validate";
    return { data: parse(payload), error: null };
  } catch (error) {
    if (policy) {
      const validationDiagnostic = stage === "validate"
        ? policy.describeValidationError?.(error)
        : undefined;
      const diagnostic = error instanceof SkillApiContractError
        ? error.message
        : validationDiagnostic !== undefined
        ? `${policy.diagnosticLabel}: ${validationDiagnostic}`
        : error instanceof ResponseByteLimitError
        ? `${policy.diagnosticLabel} response exceeds its byte limit`
        : stage === "request"
        ? `${policy.diagnosticLabel} request could not be completed`
        : stage === "decode"
        ? `${policy.diagnosticLabel} response could not be decoded as JSON`
        : `${policy.diagnosticLabel} response is invalid`;
      return { data: null, error: diagnostic.slice(0, 256) };
    }
    return {
      data: null,
      error: error instanceof Error ? error.message : `${path} request failed`,
    };
  }
}

export async function readBoundedJson(
  response: Response,
  maxBytes: number,
): Promise<unknown> {
  return JSON.parse(await readBoundedText(response, maxBytes)) as unknown;
}

export async function readBoundedText(
  response: Response,
  maxBytes: number,
): Promise<string> {
  const contentLength = response.headers.get("content-length");
  if (contentLength !== null) {
    const parsedLength = Number(contentLength);
    if (Number.isFinite(parsedLength) && parsedLength > maxBytes) {
      await response.body?.cancel();
      throw new ResponseByteLimitError();
    }
  }

  const reader = response.body?.getReader();
  if (!reader) {
    throw new Error("response body is unavailable");
  }
  const chunks: Uint8Array[] = [];
  let totalBytes = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      totalBytes += value.byteLength;
      if (totalBytes > maxBytes) {
        await reader.cancel();
        throw new ResponseByteLimitError();
      }
      chunks.push(value);
    }
  } finally {
    reader.releaseLock();
  }

  const bytes = new Uint8Array(totalBytes);
  let offset = 0;
  for (const chunk of chunks) {
    bytes.set(chunk, offset);
    offset += chunk.byteLength;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    throw new ResponseTextDecodeError();
  }
}

async function requireJson<T>(
  response: Response,
  path: string,
  parse: (value: unknown) => T,
  maxResponseBytes?: number,
): Promise<T> {
  if (!response.ok) {
    if (maxResponseBytes !== undefined) {
      await response.body?.cancel();
      throw new Error(`${path} request failed (${response.status})`);
    }
    const text = await response.text();
    throw new Error(text || `${path} request failed (${response.status})`);
  }
  const value: unknown = maxResponseBytes === undefined
    ? await response.json()
    : await readBoundedJson(response, maxResponseBytes);
  return parse(value);
}

export async function workspaceApiJson<T>(
  path: string,
  parse: (value: unknown) => T = (value) => value as T,
  maxResponseBytes?: number,
): Promise<T> {
  return requireJson(await fetch(path), path, parse, maxResponseBytes);
}

export async function workspaceApiJsonWithBody<T>(
  path: string,
  init: RequestInit,
  parse: (value: unknown) => T = (value) => value as T,
  maxResponseBytes?: number,
): Promise<T> {
  return requireJson(
    await fetch(path, {
      headers: {
        "content-type": "application/json",
        ...(init.headers ?? {}),
      },
      ...init,
    }),
    path,
    parse,
    maxResponseBytes,
  );
}

export function formatDate(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return value;
  }
  return date.toLocaleString();
}
