import { deferPage } from "#lib/workspace/navigation/deferred.ts";
import { loadJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import { loadRuntimeJson } from "#lib/workspace/failure/runtime-control.ts";
import { parseWorkspaceRuntimeList } from "#lib/workspace/api/runtime-management.ts";
import { parseWorkspaceSigningIdentityResponse } from "#lib/workspace/settings/profile-api.ts";
import type { PageLoad } from "./$types";

export const load = deferPage(
  async ({ fetch, params }: Parameters<PageLoad>[0]) => {
    const runtimes = await loadRuntimeJson(
      fetch,
      workspaceApiPath(params.workspaceId, "/runtimes"),
      undefined,
      (value) => {
        const response = parseWorkspaceRuntimeList(value);
        if (response.workspace_id !== params.workspaceId) {
          throw new Error("Runtime list Workspace did not match the route");
        }
        return response;
      },
    );

    const signingIdentity = await loadJson(
      fetch,
      workspaceApiPath(params.workspaceId, "/settings/signing-identity"),
      undefined,
      (value) => {
        const response = parseWorkspaceSigningIdentityResponse(value);
        if (response.identity.workspace_id !== params.workspaceId) {
          throw new Error("Workspace signing identity did not match the route");
        }
        return response;
      },
    );

    const accessDenied = (status?: number) =>
      status === 401 || status === 403 || status === 404;
    return {
      signingAccessLost: accessDenied(signingIdentity.status) ||
        accessDenied(runtimes.status),
      workspaceId: params.workspaceId,
      runtimes: runtimes.data,
      runtimesError: runtimes.error,
      signingIdentity: signingIdentity.data,
      signingIdentityError: signingIdentity.error,
    };
  },
);
