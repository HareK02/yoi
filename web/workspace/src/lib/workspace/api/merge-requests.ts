import type {
  MergeRequestDetailResponse,
  MergeRequestListResponse,
  MergeRequestThreadEvent,
} from "#lib/generated/ticket-api.ts";
import { workspaceApiPath } from "./http";
import { describeHttpFailure, receiveHttpFailure } from "./http-failure.ts";

export type MergeRequestDetail = MergeRequestDetailResponse;
export type MergeRequestListPage = MergeRequestListResponse;
export type { MergeRequestThreadEvent };

// 条件の評価・target正規化はBackendが所有する。URLとAPI間では値を保持するだけにする。
const queryKeys = [
  "repository_key",
  "selector_to",
  "phase",
  "state",
  "ticket_ref",
  "selector_from",
  "assigned_to_self",
  "limit",
  "cursor",
] as const;

export function mergeRequestQuery(search: URLSearchParams): URLSearchParams {
  const query = new URLSearchParams();
  for (const key of queryKeys) {
    const value = search.get(key);
    if (value) query.set(key, value);
  }
  if (!query.has("limit")) query.set("limit", "50");
  return query;
}

export function mergeRequestQueryPagePath(
  workspaceId: string,
  search: URLSearchParams,
  cursor: string | null,
): string {
  const query = mergeRequestQuery(search);
  if (cursor === null) query.delete("cursor");
  else query.set("cursor", cursor);
  return `${mergeRequestPagePath(workspaceId)}?${query}`;
}

export function mergeRequestCollectionPath(workspaceId: string): string {
  return workspaceApiPath(workspaceId, "/merge-requests");
}

export function mergeRequestDetailPath(
  workspaceId: string,
  mergeRequestId: string,
): string {
  return workspaceApiPath(
    workspaceId,
    `/merge-requests/${encodeURIComponent(mergeRequestId)}`,
  );
}

export async function cancelMergeRequest(
  fetchFn: typeof fetch,
  workspaceId: string,
  mergeRequestId: string,
): Promise<string | null> {
  const unconfirmed = "Cancellation unconfirmed. Reload the Merge Request to check its phase.";
  try {
    const response = await fetchFn(
      `${mergeRequestDetailPath(workspaceId, mergeRequestId)}/cancel`,
      { method: "POST", redirect: "error" },
    );
    if (response.status === 204) return null;
    if (response.ok || response.status >= 500) return unconfirmed;
    const failure = await receiveHttpFailure(response);
    if (failure.status === 409) {
      return "Cancellation blocked. Reload to check whether publication is in progress or the Merge Request has completed.";
    }
    if (failure.status === 401 || failure.status === 403) {
      return "Sign in as a workspace member to cancel this Merge Request.";
    }
    return describeHttpFailure(failure, "Cancel Merge Request");
  } catch {
    return unconfirmed;
  }
}

export function mergeRequestPagePath(
  workspaceId: string,
  mergeRequestId?: string,
): string {
  const root = `/w/${encodeURIComponent(workspaceId)}/merge-requests`;
  return mergeRequestId
    ? `${root}/${encodeURIComponent(mergeRequestId)}`
    : root;
}
