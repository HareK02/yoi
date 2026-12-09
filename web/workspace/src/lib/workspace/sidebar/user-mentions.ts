import type { TicketMentionsResponse } from "#lib/generated/ticket-api.ts";
import {
  workspaceApiJson,
  workspaceApiPath,
  workspaceRoute,
} from "#lib/workspace/api/http.ts";

export function mentionPostHref(
  workspaceId: string,
  ticketRef: string,
  eventRef: string,
): string {
  return `${
    workspaceRoute(workspaceId, `/tickets/${encodeURIComponent(ticketRef)}`)
  }?${new URLSearchParams({ post: eventRef })}`;
}

export function parseTicketMentions(value: unknown): TicketMentionsResponse {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new Error("Invalid mention feed");
  }
  const page = value as Record<string, unknown>;
  if (
    Object.keys(page).some((key) =>
      !["workspace_id", "items", "next_cursor"].includes(key)
    ) || typeof page.workspace_id !== "string" ||
    !Array.isArray(page.items) || page.items.length > 100 ||
    !(page.next_cursor === null ||
      (typeof page.next_cursor === "string" && page.next_cursor.length <= 4096))
  ) throw new Error("Invalid mention feed");
  for (const item of page.items) {
    if (
      typeof item !== "object" || item === null || Array.isArray(item) ||
      Object.keys(item).some((key) =>
        !["ticket_ref", "event_ref", "at"].includes(key)
      ) ||
      typeof item.ticket_ref !== "string" || item.ticket_ref.length === 0 ||
      item.ticket_ref.length > 1024 ||
      typeof item.event_ref !== "string" || item.event_ref.length === 0 ||
      item.event_ref.length > 1024 ||
      !(item.at === null ||
        (typeof item.at === "string" && item.at.length <= 128))
    ) throw new Error("Invalid mention entry");
  }
  return page as TicketMentionsResponse;
}

export async function fetchTicketMentions(
  workspaceId: string,
  cursor: string | null = null,
): Promise<TicketMentionsResponse> {
  const query = new URLSearchParams({ limit: "20" });
  if (cursor !== null) query.set("cursor", cursor);
  const page = await workspaceApiJson(
    `${workspaceApiPath(workspaceId, "/ticket-mentions")}?${query}`,
    parseTicketMentions,
    256 * 1024,
  );
  if (page.workspace_id !== workspaceId) {
    throw new Error("Mention feed Workspace mismatch");
  }
  return page;
}
