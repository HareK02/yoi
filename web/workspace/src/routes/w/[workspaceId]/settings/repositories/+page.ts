import { browserSession } from "#lib/workspace/auth/session-state.ts";
import { loadWorkspaceRepositoryList } from "#lib/workspace/api/repositories.ts";
import type { PageLoad } from "./$types";
import { deferPage } from "#lib/workspace/navigation/deferred.ts";

export const load = deferPage(
  async ({ fetch, params }: Parameters<PageLoad>[0]) => {
    const session = browserSession.snapshot;
    const generation = browserSession.verifiedGeneration;
    const repositories = await loadWorkspaceRepositoryList(
      fetch,
      params.workspaceId,
    );
    return {
      generation,
      authentication: session.kind === "ready"
        ? session.value.authentication_reference
        : null,
      workspaceId: params.workspaceId,
      repositories: repositories.data,
      repositoriesStatus: repositories.status,
    };
  },
);
