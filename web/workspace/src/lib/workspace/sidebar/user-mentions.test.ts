import {
  fetchTicketMentions,
  mentionPostHref,
  parseTicketMentions,
} from "./user-mentions.ts";

declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};

function assert(value: unknown, message = "assertion failed"): asserts value {
  if (!value) throw new Error(message);
}

const entry = {
  ticket_ref: "T-947",
  event_ref: "ticket:42",
  at: "2026-12-09T12:00:00Z",
};
const page = { workspace_id: "W", items: [entry], next_cursor: null };

Deno.test("User mention feed parses bounded entries, including empty/null-time pages", () => {
  assert(parseTicketMentions(page).items[0].event_ref === "ticket:42");
  assert(parseTicketMentions({ ...page, items: [] }).items.length === 0);
  assert(
    parseTicketMentions({ ...page, items: [{ ...entry, at: null }] }).items[0]
      .at === null,
  );
  for (
    const invalid of [
      null,
      {},
      { ...page, account_id: "other" },
      { ...page, items: Array(101).fill(entry) },
      { ...page, next_cursor: "x".repeat(4097) },
      { ...page, items: [{ ...entry, event_ref: "" }] },
      { ...page, items: [{ ...entry, read: true }] },
    ]
  ) {
    let rejected = false;
    try {
      parseTicketMentions(invalid);
    } catch {
      rejected = true;
    }
    assert(rejected, "invalid mention feed was accepted");
  }
});

Deno.test("mention links use canonical Ticket route and T944 post query", () => {
  const url = new URL(
    mentionPostHref("workspace /", "T-947", "ticket:42 /"),
    "https://example.test",
  );
  assert(url.pathname === "/w/workspace%20%2F/tickets/T-947");
  assert(url.searchParams.get("post") === "ticket:42 /");
});

Deno.test("mention production fetch uses User route, encoded cursor, and response Workspace fence", async () => {
  const original = globalThis.fetch;
  try {
    globalThis.fetch = ((input: RequestInfo | URL) => {
      const url = new URL(String(input), "https://example.test");
      assert(url.pathname === "/api/w/W/ticket-mentions");
      assert(url.searchParams.get("limit") === "20");
      assert(url.searchParams.get("cursor") === 'opaque: {"x":1}');
      assert(!url.searchParams.has("account_id"));
      return Promise.resolve(Response.json(page));
    }) as typeof fetch;
    assert(
      (await fetchTicketMentions("W", 'opaque: {"x":1}')).items.length === 1,
    );
    globalThis.fetch = (() =>
      Promise.resolve(
        Response.json({ ...page, workspace_id: "other" }),
      )) as typeof fetch;
    let rejected = false;
    try {
      await fetchTicketMentions("W");
    } catch {
      rejected = true;
    }
    assert(rejected, "foreign Workspace feed was accepted");
    globalThis.fetch = (() =>
      Promise.resolve(
        new Response("forbidden", { status: 403 }),
      )) as typeof fetch;
    rejected = false;
    try {
      await fetchTicketMentions("W");
    } catch {
      rejected = true;
    }
    assert(rejected, "membership rejection was hidden");
  } finally {
    globalThis.fetch = original;
  }
});
