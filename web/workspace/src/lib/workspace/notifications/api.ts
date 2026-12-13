import {
  workspaceApiJsonWithBody,
  workspaceApiPath,
  workspaceRoute,
} from "#lib/workspace/api/http.ts";
import { browserSession } from "#lib/workspace/auth/session-state.ts";
import type {
  NotificationGateway,
  NotificationPage,
  UserNotification,
} from "./model.ts";

function record(value: unknown): Record<string, unknown> {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new Error("Invalid notification payload");
  }
  return value as Record<string, unknown>;
}
function exact(value: Record<string, unknown>, keys: string[]): void {
  if (
    Object.keys(value).length !== keys.length ||
    keys.some((key) => !(key in value))
  ) throw new Error("Invalid notification fields");
}
function text(value: unknown): string {
  if (typeof value !== "string" || !value.length || value.length > 8192) {
    throw new Error("Invalid notification string");
  }
  return value;
}
function nullableText(value: unknown): string | null {
  return value == null ? null : text(value);
}

export function parseNotification(value: unknown): UserNotification {
  const item = record(value), target = record(item.target);
  exact(item, ["id", "at", "read_at", "target"]);
  exact(target, ["kind", "ticket_ref", "event_ref"]);
  if (target.kind !== "ticket_post") {
    throw new Error("Unsupported notification target");
  }
  return {
    id: text(item.id),
    at: text(item.at),
    read_at: nullableText(item.read_at),
    target: {
      kind: "ticket_post",
      ticket_ref: text(target.ticket_ref),
      event_ref: text(target.event_ref),
    },
  };
}
export function parseNotificationPage(value: unknown): NotificationPage {
  const page = record(value);
  exact(page, [
    "workspace_id",
    "items",
    "removed_ids",
    "next_cursor",
    "sync_cursor",
  ]);
  if (
    !Array.isArray(page.items) || page.items.length > 100 ||
    !Array.isArray(page.removed_ids) || page.removed_ids.length > 100
  ) throw new Error("Invalid notification page");
  return {
    workspace_id: text(page.workspace_id),
    items: page.items.map(parseNotification),
    removed_ids: page.removed_ids.map(text),
    next_cursor: nullableText(page.next_cursor),
    sync_cursor: text(page.sync_cursor),
  };
}

export function notificationHref(
  workspaceId: string,
  item: UserNotification,
): string {
  return `${
    workspaceRoute(
      workspaceId,
      `/tickets/${encodeURIComponent(item.target.ticket_ref)}`,
    )
  }?${new URLSearchParams({ post: item.target.event_ref })}`;
}

export function notificationGateway(workspaceId: string): NotificationGateway {
  const generation = browserSession.authenticationGeneration;
  const stamp = browserSession.authenticationStamp;
  async function request<T>(
    suffix: string,
    signal: AbortSignal,
    method: string,
    parse: (value: unknown) => T,
  ): Promise<T> {
    const current = () =>
      !signal.aborted &&
      browserSession.authenticationGeneration === generation &&
      browserSession.authenticationStamp === stamp;
    if (!current()) throw new Error("Notification session changed");
    const result = await workspaceApiJsonWithBody(
      workspaceApiPath(workspaceId, `/user-notifications${suffix}`),
      { method, signal: AbortSignal.any([signal, AbortSignal.timeout(15000)]) },
      parse,
      256 * 1024,
    );
    if (!current()) throw new Error("Notification session changed");
    return result;
  }
  return {
    page: (query, signal) =>
      request(
        `?${new URLSearchParams({ limit: "20", ...query })}`,
        signal,
        "GET",
        (value) => {
          const page = parseNotificationPage(value);
          if (page.workspace_id !== workspaceId) {
            throw new Error("Notification workspace changed");
          }
          return page;
        },
      ),
    read: (id, signal) =>
      request(`/${encodeURIComponent(id)}/read`, signal, "POST", (value) => {
        const item = parseNotification(value);
        if (item.id !== id) throw new Error("Notification identity changed");
        return item;
      }),
  };
}
