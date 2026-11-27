import { error, redirect } from "@sveltejs/kit";
import type { TicketMigrationTarget } from "#lib/generated/ticket-api.ts";
import { loadJson, workspaceApiPath } from "#lib/workspace/api/http.ts";
import { TICKET_BROWSER_API_LOAD_POLICY } from "#lib/workspace/api/ticket-browser.ts";
import { browserUrlSuffix } from "#lib/workspace/auth/routes.ts";
import { resourceKey } from "#lib/workspace/resource-links.ts";
import type { LoadEvent } from "@sveltejs/kit";

function parseMigrationOrigin(value: unknown): TicketMigrationTarget {
  if (
    typeof value !== "object" || value === null || Array.isArray(value) ||
    !("ticket_id" in value) || typeof value.ticket_id !== "string" ||
    value.ticket_id.length === 0
  ) {
    throw new Error("Invalid migration origin response");
  }
  return { ticket_id: value.ticket_id };
}

// 旧Objective由来の解決は専用経路で行い、通常Ticketの任意slugへ意味を追加しない。
export const load = async (
  { fetch, params, url, parent }: LoadEvent<{ workspaceId: string; objectiveId: string }>,
) => {
  await parent();
  const origin = await loadJson(
    fetch,
    workspaceApiPath(
      params.workspaceId,
      `/tickets/migration-origins/objective/${
        encodeURIComponent(resourceKey(params.objectiveId))
      }`,
    ),
    undefined,
    parseMigrationOrigin,
    TICKET_BROWSER_API_LOAD_POLICY,
  );
  if (!origin.data) {
    const message = origin.error ?? "Migration origin could not be loaded";
    if (
      origin.status !== undefined && origin.status >= 400 &&
      origin.status <= 599
    ) {
      error(origin.status, message);
    }
    throw new Error(message);
  }
  redirect(
    308,
    `/w/${encodeURIComponent(params.workspaceId)}/tickets/${
      encodeURIComponent(origin.data.ticket_id)
    }${browserUrlSuffix(url)}`,
  );
};
