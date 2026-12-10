// @vitest-environment happy-dom
import { cleanup, render, waitFor, within } from "@testing-library/svelte";
import { afterEach, expect, test, vi } from "vitest";
import responses from "../../../../test/ticket-real-api/fixtures/activity-responses.json";
import provenance from "../../../../test/ticket-real-api/fixtures/activity-responses.provenance.json";
import { loadJson } from "#lib/workspace/api/http.ts";
import {
  parseTicketDetail,
  TICKET_BROWSER_API_LOAD_POLICY,
} from "#lib/workspace/api/ticket-browser.ts";
import {
  conversationIdentityKey,
  parseConversationCommentReceipt,
} from "#lib/workspace/api/ticket-conversation.ts";
import { parseActivityMembers } from "./ticket-activity-reader.ts";
import TicketTimeline from "./TicketTimeline.svelte";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

// T947の認可済み隔離router/SQLiteから保存した生HTTP bodyを再生する。
// 新しいBackend実行や認証の再試験ではなく、現reader/parser→Timeline DOMの接続を検証する。
// 由来とtransfer hashはfixture隣のactivity-responses.provenance.jsonに保持する。
test("captured Backend HTTP bodies reach current activity reader, stable authors, replies and DOM without delegation or live-work inference", async () => {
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
      String(input).endsWith("/conversation-members")
        ? responses.members
        : responses.detail,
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
    load: async (post) =>
      ticket.events.find((value) => value.event_ref === post.event_ref)!,
    save: async () => {
      throw new Error("This replay never writes");
    },
  });
  await waitFor(() =>
    expect(view.queryByText(/Loading conversation members/)).toBeNull()
  );
  const evidence = within(
    view.getByRole("region", { name: "Conversation evidence" }),
  );
  const members = parseActivityMembers(JSON.parse(responses.members));
  expect(members).toHaveLength(4);
  expect(
    new Set(members.map((member) => conversationIdentityKey(member.principal)))
      .size,
  ).toBe(4);
  for (const member of members) {
    expect(evidence.getByText(member.label)).toBeTruthy();
  }
  expect(evidence.getAllByText("User")).toHaveLength(2);
  expect(evidence.getAllByText("Subject")).toHaveLength(2);
  expect(evidence.getAllByText("Reply saved")).toHaveLength(3);
  expect(evidence.getAllByRole("button", { name: "Read reply source" }))
    .toHaveLength(3);
  expect(evidence.getByText(receipt.body)).toBeTruthy();
  expect(
    ticket.events.find((post) => post.event_ref === receipt.event_ref)
      ?.attributes.reply_to,
  ).toBe(receipt.reply_to);
  expect(evidence.queryByText("Participation only")).toBeNull();
  expect(evidence.getByText(/Current activity unknown/)).toBeTruthy();
  expect(evidence.queryByText(/Last self-report/)).toBeNull();
  expect(view.container.textContent).not.toMatch(
    /Worker running|Runtime accepted|unfinished tasks|heartbeat/,
  );
  expect(fetcher.mock.calls.map(([path]) => String(path))).toEqual([
    path,
    `${path}/conversation-members`,
  ]);
});
