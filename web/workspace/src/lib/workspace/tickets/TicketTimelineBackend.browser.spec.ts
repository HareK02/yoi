// @vitest-environment happy-dom
import { cleanup, render } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import responses from "../../../../test/ticket-real-api/fixtures/activity-responses.json";
import provenance from "../../../../test/ticket-real-api/fixtures/activity-responses.provenance.json";
import { loadJson } from "#lib/workspace/api/http.ts";
import {
  parseTicketDetail,
  TICKET_BROWSER_API_LOAD_POLICY,
} from "#lib/workspace/api/ticket-browser.ts";
import { parseConversationCommentReceipt } from "#lib/workspace/api/ticket-conversation.ts";
import TicketTimeline from "./TicketTimeline.svelte";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// T947の認可済み隔離router/SQLiteから保存した生HTTP bodyを再生する。
// 新しいBackend実行や認証の再試験ではなく、現parser→Timeline DOMの接続を検証する。
// 由来とtransfer hashはfixture隣のactivity-responses.provenance.jsonに保持する。
test("captured Backend comments and replies reach Timeline without an Evidence panel or a dedicated member read", async () => {
  for (const field of ["detail", "members", "receipt"] as const) {
    const bytes = await crypto.subtle.digest(
      "SHA-256",
      new TextEncoder().encode(responses[field]),
    );
    const hash = Array.from(new Uint8Array(bytes)).map((value) =>
      value.toString(16).padStart(2, "0")
    ).join("");
    expect(hash).toBe(provenance.body_sha256[field]);
  }
  const fetcher = vi.fn(async (input: RequestInfo | URL) =>
    new Response(
      String(input).endsWith("/conversation-members") ? responses.members : responses.detail,
      { headers: { "Content-Type": "application/json" } },
    )
  );
  vi.stubGlobal("fetch", fetcher);
  const path = "/api/w/recorded-fixture/tickets/T-1";
  const response = await loadJson(
    fetcher,
    path,
    undefined,
    parseTicketDetail,
    TICKET_BROWSER_API_LOAD_POLICY,
  );
  expect(response.error).toBeNull();
  const ticket = response.data!;
  const receipt = parseConversationCommentReceipt(
    JSON.parse(responses.receipt),
  );
  expect(ticket.id).toBe(receipt.ticket_id);
  expect(ticket.assignment_tracking).toHaveLength(0);
  const view = render(TicketTimeline, {
    ticket,
    path,
    busy: false,
    load: async (post) => ticket.events.find((value) => value.event_ref === post.event_ref)!,
    save: async () => {
      throw new Error("This replay never writes");
    },
  });
  expect(view.queryByRole("region", { name: "Conversation evidence" })).toBeNull();
  const posts = view.getAllByRole("article", { name: "Discussion post" });
  expect(posts).toHaveLength(ticket.events.filter((post) => post.kind === "comment").length);
  for (const post of ticket.events.filter((post) => post.kind === "comment")) {
    expect(posts.some((node) => node.textContent?.includes(post.body!))).toBe(true);
  }
  expect(view.getAllByRole("button", { name: "Read reply source" })).toHaveLength(3);
  expect(
    ticket.events.find((post) => post.event_ref === receipt.event_ref)
      ?.attributes.reply_to,
  ).toBe(receipt.reply_to);
  expect(view.container.textContent).not.toMatch(
    /Worker running|Runtime accepted|unfinished tasks|heartbeat/,
  );
  expect(fetcher.mock.calls.map(([path]) => String(path))).toEqual([
    path,
  ]);
});
