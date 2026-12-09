import type {
  TicketDetail,
  TicketEventDetail,
} from "#lib/generated/ticket-api.ts";
import { loadJson } from "#lib/workspace/api/http.ts";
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
    throw new Error(response.error ?? "History could not be loaded");
  }
  return response.data;
}

export function historyRefreshCursors(events: TicketEventDetail[]): number[] {
  const cursors: number[] = [];
  // 取得済みの連続区間ごとに再読取りする。大きな未取得gapを暗黙に全取得しない。
  let end = 0;
  for (let index = events.length - 1; index >= 0; index--) {
    const sequence = events[index].sequence;
    if (
      end === 0 || sequence < end - 100 ||
      (index + 1 < events.length && sequence + 1 !== events[index + 1].sequence)
    ) {
      end = sequence + 1;
      cursors.push(end);
    }
  }
  return cursors.reverse();
}

// 各取得済み境界と最新を再読取りする。部分失敗では呼出元の取得済み表示を置き換えない。
export async function refreshHistory(
  boundaries: number[],
  read: (before: number | null) => Promise<TicketDetail>,
): Promise<TicketDetail[]> {
  const pages = [];
  for (const before of new Set(boundaries)) pages.push(await read(before));
  pages.push(await read(null));
  return pages;
}
