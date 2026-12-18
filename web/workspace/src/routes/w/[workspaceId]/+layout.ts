import { error } from "@sveltejs/kit";
import {
  type ApiResult,
  loadJson,
  workspaceApiPath,
} from "#lib/workspace/api/http.ts";
import { loadWorkspaceRepositoryList } from "#lib/workspace/api/repositories.ts";
import type { WorkspaceResponse } from "#lib/generated/legacy-server-api.ts";
import { parseWorkspaceResponse } from "#lib/workspace/api/workspace-model.ts";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { isSigningAccessDenial } from "#lib/workspace/settings/profile-api.ts";
import { runtimeManagementSession } from "#lib/workspace/settings/runtime-management-visit.svelte.ts";
import { settle } from "#lib/workspace/navigation/deferred.ts";
import type { LayoutLoad } from "./$types";

export const load = async (
  { fetch, params, parent }: Parameters<LayoutLoad>[0],
) => {
  await parent();
  const workspaceId = params.workspaceId;
  const managementSession = runtimeManagementSession();
  const session = browserSession.snapshot;
  const identityAccessGeneration = browserSession.verifiedGeneration;
  const authentication = session.kind === "ready"
    ? session.value.authentication_reference
    : null;
  const workspaceResult = loadJson(
    fetch,
    workspaceApiPath(workspaceId, "/workspace"),
    undefined,
    parseWorkspaceResponse,
    { diagnosticLabel: "Workspace API", maxResponseBytes: 1024 * 1024 },
  );
  const repositories = loadWorkspaceRepositoryList(fetch, workspaceId);
  function settingsAccess(permission: "manage_runtimes" | "delete_workspace") {
    return workspaceResult.then((result) =>
      result.data?.workspace_id === workspaceId
        ? result.data.permissions[permission]
        : isSigningAccessDenial(result.status)
        ? false
        : null
    );
  }
  const managementAccess = settingsAccess("manage_runtimes");
  return {
    deferredWorkspace: settle(loadWorkspace(workspaceResult, repositories)),
    // Permission loss must not wait for the independent repository read.
    deferredWorkspaceSettingsAccess: managementAccess,
    deferredRuntimeManagementAccess: managementAccess.then((allowed) => ({ session: managementSession, allowed })),
    deferredWorkspaceIdentityAccess: settingsAccess("delete_workspace").then((
      allowed,
    ) => ({
      allowed,
      generation: identityAccessGeneration,
      authentication,
    })),
  };
};

async function loadWorkspace(
  workspace: Promise<ApiResult<WorkspaceResponse>>,
  repositoriesResult: ReturnType<typeof loadWorkspaceRepositoryList>,
) {
  const [workspaceResult, repositoryResult] = await Promise.all([
    workspace,
    repositoriesResult,
  ]);
  const workspaceData = workspaceResult.data;
  const workspaceError = workspaceResult.error;
  if (!workspaceData) {
    const message = workspaceError ?? "Workspace details could not be loaded";
    const status = workspaceResult.status;
    if (status !== undefined && status >= 400 && status <= 599) {
      error(status, message);
    }
    // Transport/decoding failures do not prove that the Workspace was removed.
    throw new Error(message);
  }

  const repositories = repositoryResult.data;
  const repositoriesError = repositoryResult.error;

  return {
    workspace: workspaceData,
    workspaceError: null,
    repositories,
    repositoriesError,
  };
}
