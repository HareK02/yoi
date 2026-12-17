import { HttpResponseError } from "./http.ts";
import {
  conversationCommentOperation,
  conversationIdentityKey,
  conversationPostContext,
  createTicketConversationClient,
  parseConversationCandidates,
  parseConversationCommentReceipt,
} from "./ticket-conversation.ts";

declare const Deno: {
  test(name: string, fn: () => Promise<void> | void): void;
};
function assert(value: unknown): asserts value {
  if (!value) throw new Error("Assertion failed");
}
function equal(actual: unknown, expected: unknown): void {
  assert(JSON.stringify(actual) === JSON.stringify(expected));
}
function rejects(fn: () => unknown): void {
  let rejected = false;
  try {
    fn();
  } catch {
    rejected = true;
  }
  assert(rejected);
}
const user = {
  kind: "user" as const,
  account_id: "account-a",
  display_name: "Same name",
};
const subject = {
  kind: "subject" as const,
  subject_id: "subject-a",
  display_name: "Same name",
};
const receipt = {
  ticket_id: "ticket-id",
  event_ref: "event:9",
  operation_key: "same-key",
  author: { kind: "user" as const, account_id: "account-a" },
  body: "Exact body",
  mentions: [{ kind: "subject" as const, subject_id: "subject-a" }],
  reply_to: "event:7",
  at: "2026-12-09T21:00:00Z",
};

Deno.test("candidate selection keeps stable User and Subject identities, never display-name keys", () => {
  const page = parseConversationCandidates({
    candidates: [user, subject, { ...user, account_id: "account-b" }],
    next_cursor: "opaque+cursor",
  });
  equal(page.candidates.map(conversationIdentityKey), [
    '["user","account-a"]',
    '["subject","subject-a"]',
    '["user","account-b"]',
  ]);
  equal(page.next_cursor, "opaque+cursor");
  equal(parseConversationCandidates({ candidates: [] }).next_cursor, null);
  equal(
    parseConversationCandidates({ candidates: [], next_cursor: null })
      .next_cursor,
    null,
  );
});
Deno.test("candidate parser rejects guessed, legacy, ambiguous and unbounded identities", () => {
  for (
    const item of [
      { kind: "user", display_name: "Name" },
      { kind: "user", account_id: "", display_name: "Name" },
      { kind: "subject", subject_id: "s", display_name: "" },
      { kind: "worker", worker_id: "w", display_name: "Worker" },
      { kind: "workspace_agent", agent_key: "a", display_name: "Agent" },
      { kind: "subject", account_id: "a", display_name: "Name" },
    ]
  ) rejects(() => parseConversationCandidates({ candidates: [item] }));
  rejects(() => parseConversationCandidates({ candidates: [user, user] }));
  rejects(() =>
    parseConversationCandidates({ candidates: Array(1001).fill(user) })
  );
  rejects(() =>
    parseConversationCandidates({ candidates: [], next_cursor: "" })
  );
  rejects(() => parseConversationCandidates({ candidates: null }));
});
Deno.test("comment snapshots exact body, strips names, deduplicates only stable identities and encodes route", () => {
  const recipients = [user, subject, user];
  const operation = conversationCommentOperation(
    "workspace one",
    "T/2",
    "key-1",
    "  @Name\nPlease look  ",
    recipients,
    "event:7",
  );
  equal(
    operation.path,
    "/api/w/workspace%20one/tickets/T%2F2/conversation-comments",
  );
  equal(operation.method, "POST");
  equal(JSON.parse(operation.body!), {
    operation_key: "key-1",
    body: "  @Name\nPlease look  ",
    mentions: [{ kind: "user", account_id: "account-a" }, {
      kind: "subject",
      subject_id: "subject-a",
    }],
    reply_to: "event:7",
  });
  recipients[0] = { ...user, account_id: "changed" };
  assert(!operation.body!.includes("changed") && Object.isFrozen(operation));
});
Deno.test("plain comments never infer mentions from text or reply identity from names", () => {
  const operation = conversationCommentOperation(
    "ws",
    "T-2",
    "key",
    "@Same name or a UUID is just text",
    [],
    null,
  );
  equal(JSON.parse(operation.body!).mentions, []);
  assert(!("recipients" in JSON.parse(operation.body!)));
  equal(JSON.parse(operation.body!).reply_to, null);
  rejects(() =>
    conversationCommentOperation("ws", "T-2", "", "body", [], null)
  );
  rejects(() =>
    conversationCommentOperation("ws", "T-2", "key", "  ", [], null)
  );
  rejects(() =>
    conversationCommentOperation("ws", "T-2", "key", "body", [], "")
  );
});
Deno.test("candidate client uses Ticket-scoped endpoint and opaque cursor without owner-member fallback", async () => {
  const original = globalThis.fetch;
  const paths: string[] = [];
  globalThis.fetch = async (input) => {
    paths.push(String(input));
    return Response.json({ candidates: [user], next_cursor: null });
  };
  try {
    await createTicketConversationClient().candidates("ws", "T-2", null);
    await createTicketConversationClient().candidates(
      "ws",
      "T-2",
      "opaque+ /cursor",
    );
    equal(paths, [
      "/api/w/ws/tickets/T-2/conversation-candidates",
      "/api/w/ws/tickets/T-2/conversation-candidates?cursor=opaque%2B+%2Fcursor",
    ]);
  } finally {
    globalThis.fetch = original;
  }
});
Deno.test("ambiguous comment response is retried with byte-identical request, never /comments or /events", async () => {
  const original = globalThis.fetch;
  const requests: unknown[] = [];
  globalThis.fetch = async (input, init) => {
    requests.push({
      path: String(input),
      method: init?.method,
      body: init?.body,
    });
    if (requests.length === 1) {
      throw new TypeError("connection lost after save");
    }
    return Response.json(receipt);
  };
  try {
    const client = createTicketConversationClient();
    const operation = conversationCommentOperation(
      "ws",
      "T-2",
      "same-key",
      "Exact body",
      [subject],
      "event:7",
    );
    let unknown = false;
    try {
      await client.comment(operation);
    } catch {
      unknown = true;
    }
    assert(unknown && requests.length === 1);
    equal(await client.comment(operation), receipt);
    equal(requests[0], requests[1]);
    assert(JSON.stringify(requests[1]).includes("conversation-comments"));
  } finally {
    globalThis.fetch = original;
  }
});
Deno.test("candidate denial is not treated as empty or retried against privileged member list", async () => {
  const original = globalThis.fetch;
  const paths: string[] = [];
  globalThis.fetch = async (input) => {
    paths.push(String(input));
    return new Response(null, { status: 403 });
  };
  try {
    let denied = false;
    try {
      await createTicketConversationClient().candidates("ws", "T-2", null);
    } catch (error) {
      denied = error instanceof HttpResponseError && error.status === 403;
    }
    assert(denied && paths.length === 1);
  } finally {
    globalThis.fetch = original;
  }
});
Deno.test("receipt retains original input and authenticated identity without a replay or work-success field", () => {
  equal(parseConversationCommentReceipt(receipt), receipt);
  const originalBody = "  original input\n@Same name  ";
  equal(
    parseConversationCommentReceipt({
      ...receipt,
      body: originalBody,
      reply_to: null,
    }),
    { ...receipt, body: originalBody, reply_to: null },
  );
  for (
    const value of [
      {},
      { event_ref: "event:1", replayed: false },
      { ...receipt, event_ref: "" },
      { ...receipt, operation_key: "" },
      { ...receipt, body: null },
      { ...receipt, author: { kind: "worker", worker_id: "w" } },
      { ...receipt, mentions: null },
      {
        ...receipt,
        mentions: [{ kind: "subject", display_name: "Not an identity" }],
      },
      { ...receipt, reply_to: undefined },
      { ...receipt, reply_to: "" },
      { ...receipt, at: null },
      { ...receipt, replayed: true },
      { ...receipt, work_completed: true },
    ]
  ) rejects(() => parseConversationCommentReceipt(value));
});
Deno.test("exact receipt response can contain the original large body rather than a truncated summary", async () => {
  const original = globalThis.fetch;
  const largeReceipt = { ...receipt, body: "x\\n".repeat(150_000) };
  globalThis.fetch = async () => Response.json(largeReceipt);
  try {
    const operation = conversationCommentOperation(
      "ws",
      "T-2",
      "same-key",
      largeReceipt.body,
      [subject],
      "event:7",
    );
    equal(
      await createTicketConversationClient().comment(operation),
      largeReceipt,
    );
  } finally {
    globalThis.fetch = original;
  }
});
Deno.test("reply and mentions projection reads only explicit attributes; names remain presentation", () => {
  equal(
    conversationPostContext({
      reply_to: "event:7",
      mentions: JSON.stringify([user, subject]),
    }),
    { replyTo: "event:7", mentions: [user, subject], invalid: false },
  );
  equal(conversationPostContext({}), {
    replyTo: null,
    mentions: [],
    invalid: false,
  });
  equal(
    conversationPostContext({
      mentions: JSON.stringify([{ kind: "subject", subject_id: "s" }]),
    }).mentions,
    [{ kind: "subject", subject_id: "s" }],
  );
});
Deno.test("malformed projected context is unavailable, never guessed from arbitrary event references", () => {
  for (
    const mentions of [
      "{",
      "{}",
      JSON.stringify([{ kind: "worker", worker_id: "w" }]),
    ]
  ) {
    equal(conversationPostContext({ mentions }), {
      replyTo: null,
      mentions: [],
      invalid: true,
    });
  }
});
