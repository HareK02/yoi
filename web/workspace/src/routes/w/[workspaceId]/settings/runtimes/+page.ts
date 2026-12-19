import { settle } from "#lib/workspace/navigation/deferred.ts";
import { loadJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import { loadRuntimeJson } from "#lib/workspace/failure/runtime-control.ts";
import { parseWorkspaceRuntimeList } from "#lib/workspace/api/runtime-management.ts";
import {
  isSigningAccessDenial,
  parseWorkspaceSigningIdentityResponse,
} from "#lib/workspace/settings/profile-api.ts";
import type { PageLoad } from "./$types";

export const load = ({ fetch, params, parent }: Parameters<PageLoad>[0]) => {
  const listReadStarted = performance.now();
  const workspaceId = params.workspaceId;
  const runtimes = parent().then(() =>
    loadRuntimeJson(
      fetch,
      workspaceApiPath(workspaceId, "/runtimes"),
      undefined,
      (value) => {
        const response = parseWorkspaceRuntimeList(value);
        if (response.workspace_id !== workspaceId) {
          throw new Error("Runtime list Workspace did not match the route");
        }
        return response;
      },
    )
  );
  const signingIdentity = runtimes.then(() =>
    loadJson(
      fetch,
      workspaceApiPath(workspaceId, "/settings/signing-identity"),
      undefined,
      (value) => {
        const response = parseWorkspaceSigningIdentityResponse(value);
        if (response.identity.workspace_id !== workspaceId) {
          throw new Error("Workspace signing identity did not match the route");
        }
        return response;
      },
    )
  );

  // A definitive denial must not wait for the sibling read to settle.
  const deferredRuntimeSigningDenial = runtimes.then(
    async (result) =>
      isSigningAccessDenial(result.status) ||
      isSigningAccessDenial((await signingIdentity).status),
    () => false,
  );
  return {
    deferredRuntimeSigningDenial,
    deferredRuntimeManagementDenial: deferredRuntimeSigningDenial,
    listReadStarted,
    deferredPage: settle(
      Promise.all([runtimes, signingIdentity]).then(([runtimes, identity]) => ({
        signingAccessLost: isSigningAccessDenial(identity.status) ||
          isSigningAccessDenial(runtimes.status),
        workspaceId,
        runtimes: runtimes.data,
        runtimesError: runtimes.error,
        signingIdentity: identity.data,
        signingIdentityError: identity.error,
      })),
    ),
  };
};
