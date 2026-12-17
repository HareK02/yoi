import type {
  TicketDetail,
  TicketEventDetail,
} from "#lib/generated/ticket-api.ts";
import { HttpResponseError, loadJson } from "#lib/workspace/api/http.ts";
import {
  parseTicketDetail,
  TICKET_BROWSER_API_LOAD_POLICY,
} from "#lib/workspace/api/ticket-browser.ts";

export function mergeHistory(
  retained: TicketEventDetail[],
  incoming: TicketEventDetail[],
): TicketEventDetail[] {
  const posts = new Map(retained.map((post) => [post.event_ref, post]));
  for (const post of incoming) {
    if (post.is_initial) continue;
    const previous = posts.get(post.event_ref);
    posts.set(
      post.event_ref,
      previous && !previous.body_truncated && post.body_truncated &&
        previous.body_digest === post.body_digest
        ? { ...post, body: previous.body, body_truncated: false }
        : post,
    );
  }
  return [...posts.values()].sort((a, b) => a.sequence - b.sequence);
}

// 単独postのsequenceは初期本文を含む。履歴の位置を上書きせずidentityだけで置換する。
export function replacePost(
  events: TicketEventDetail[],
  post: TicketEventDetail,
): TicketEventDetail[] {
  return events.map((event) =>
    event.event_ref === post.event_ref
      ? { ...post, sequence: event.sequence }
      : event
  );
}

export function historyGaps(
  events: TicketEventDetail[],
): Array<{ before: number; count: number }> {
  let next = 0;
  const gaps = [];
  for (const event of events) {
    if (!Number.isSafeInteger(event.sequence) || event.sequence < next) {
      throw new Error("Invalid history sequence");
    }
    if (event.sequence > next) {
      gaps.push({ before: event.sequence, count: event.sequence - next });
    }
    next = event.sequence + 1;
  }
  return gaps;
}

export async function readHistoryPage(
  path: string,
  before: number | null,
  fetcher: typeof fetch = fetch,
): Promise<TicketDetail> {
  const request = {
    event_limit: 100,
    ...(before === null ? {} : { event_cursor: String(before) }),
  };
  const response = await loadJson(
    fetcher,
    `${path}/show`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(request),
    },
    parseTicketDetail,
    TICKET_BROWSER_API_LOAD_POLICY,
  );
  if (!response.data) {
    if (response.failure) throw new HttpResponseError(response.failure);
    throw new Error(response.error ?? "History could not be loaded");
  }
  return response.data;
}
