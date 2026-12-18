import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { deferPage } from "#lib/workspace/navigation/deferred.ts";
import { workspaceApiPath } from "#lib/workspace/api/http.ts";
import { loadRuntimeJson } from "#lib/workspace/failure/runtime-control.ts";
import { parseWorkspaceRuntimeDetail } from "#lib/workspace/api/runtime-management.ts";
import type { PageLoad } from "./$types";

export function _loadRuntimeDetail(
  fetch: typeof globalThis.fetch,
  workspaceId: string,
  runtimeId: string,
  init?: RequestInit,
) {
  return loadRuntimeJson(
    fetch,
    workspaceApiPath(workspaceId, `/runtimes/${encodeURIComponent(runtimeId)}`),
    init,
    (value) => {
      const response = parseWorkspaceRuntimeDetail(value);
      if (
        response.workspace_id !== workspaceId ||
        response.runtime.runtime_id !== runtimeId
      ) {
        throw new Error("Runtime detail did not match the route");
      }
      return response;
    },
  );
}

const loadDetail = deferPage(
  async ({ fetch, params }: Parameters<PageLoad>[0]) => {
    const { workspaceId, runtimeId } = params;
    // 詳細の取得中に認証が変わっても、旧登録を新しい主体の削除対象にしない。
    const session = browserSession.snapshot;
    const generation = browserSession.verifiedGeneration;
    // 親の認証待ちをまたぐため、遷移開始と実際の詳細取得は別に記録する。
    const detailStarted = performance.now();
    const detail = await _loadRuntimeDetail(fetch, workspaceId, runtimeId);
    return {
      workspaceId,
      runtimeId,
      generation,
      detailStarted,
      authentication: session.kind === "ready"
        ? session.value.authentication_reference
        : null,
      actor: session.kind === "ready" ? session.value.actor : null,
      runtimeDetail: detail.data,
      runtimeDetailError: detail.error,
      runtimeDetailDenied: detail.status === 401 || detail.status === 403,
    };
  },
);

// 親の認証・権限取得を含む読取全体の開始時点（SSRなしの同一ページ内）。
export const load = (event: Parameters<PageLoad>[0]) => {
  const readStarted = performance.now();
  const detail = loadDetail(event);
  return {
    readStarted,
    ...detail,
    deferredRuntimeManagementDenial: detail.deferredPage.then(
      (result) => result.ok && result.data.runtimeDetailDenied,
    ),
  };
};
