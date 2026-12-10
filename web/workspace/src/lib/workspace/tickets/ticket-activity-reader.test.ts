declare const Deno: {
  test(name: string, fn: () => void | Promise<void>): void;
};
function equal(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`,
    );
  }
}
function rejects(operation: () => unknown): void {
  try {
    operation();
  } catch {
    return;
  }
  throw new Error("Expected invalid response to be rejected");
}
import {
  normalizeActivityConversation,
  parseActivityMembers,
  readActivityMembers,
} from "./ticket-activity-reader.ts";
import { projectTicketActivity } from "./ticket-activity.ts";
import { activityWireFixture } from "./ticket-activity-reader.test-fixtures.ts";

Deno.test("member directory preserves User/Subject principals separately from duplicate display labels", () => {
  const { directory } = activityWireFixture();
  const members = parseActivityMembers(directory);
  equal(members.map((member) => [member.principal.kind, member.label]), [
    ["user", "Mika"],
    ["user", "Mika"],
    ["subject", "Producer"],
    ["subject", "Designer"],
  ]);
  equal(parseActivityMembers({ candidates: [], next_cursor: null }), []);
});

Deno.test("wrong Tool shape, partial cursor, malformed principals and duplicate identities are not an empty success", () => {
  const { directory } = activityWireFixture();
  for (
    const value of [
      directory.candidates,
      { candidates: [], next_cursor: "next-page" },
      { candidates: [] },
      {
        candidates: [directory.candidates[0], directory.candidates[0]],
        next_cursor: null,
      },
      {
        candidates: [{
          kind: "worker",
          worker_id: "old-body",
          display_name: "Producer",
        }],
        next_cursor: null,
      },
    ]
  ) rejects(() => parseActivityMembers(value));
});

Deno.test("HTTP member reader uses bounded authorized GET and suppresses rejection response bodies", async () => {
  const { directory } = activityWireFixture();
  const calls: string[] = [];
  const controller = new AbortController();
  const members = await readActivityMembers(
    "/api/w/team/tickets/T-948",
    controller.signal,
    (async (path, init) => {
      calls.push(String(path));
      equal(init?.signal, controller.signal);
      equal(init?.method, undefined);
      return Response.json(directory);
    }) as typeof fetch,
  );
  equal(calls, ["/api/w/team/tickets/T-948/conversation-members"]);
  equal(members.length, 4);
  for (const status of [403, 404]) {
    let message = "";
    try {
      await readActivityMembers(
        "/api/ticket",
        undefined,
        (async () =>
          new Response("SECRET private response", { status })) as typeof fetch,
      );
    } catch (error) {
      message = String(error);
    }
    equal(message.includes(String(status)), true);
    equal(message.includes("SECRET"), false);
  }
  let oversized = "";
  try {
    await readActivityMembers(
      "/api/ticket",
      undefined,
      (async () =>
        new Response("{}", {
          headers: { "content-length": String(256 * 1024 + 1) },
        })) as typeof fetch,
    );
  } catch (error) {
    oversized = String(error);
  }
  equal(oversized.includes("byte limit"), true);
});

Deno.test("public post attributes connect stable authors and reply refs without label, Worker or original-input inference", () => {
  const { ticket, directory } = activityWireFixture();
  const conversation = normalizeActivityConversation(
    parseActivityMembers(directory),
    ticket.events,
  );
  const sources = projectTicketActivity(ticket, ticket.events, conversation);
  const reply = sources.find((source) => source.postRef === "post:101")!;
  equal([reply.actor, reply.actorKind, reply.kind, reply.replyTo], [
    "Producer",
    "subject",
    "reply",
    "post:3-outside-range",
  ]);
  equal(sources.filter((source) => source.kind === "participation").length, 2);
  const noRoster = normalizeActivityConversation(null, ticket.events);
  equal(noRoster.members, null);
  equal(
    projectTicketActivity(ticket, ticket.events, noRoster).find((source) =>
      source.postRef === "post:100"
    )?.actorKind,
    "user",
  );
  ticket.events[0].attributes = {
    conversation_comment_input: JSON.stringify({
      author: { kind: "subject", subject_id: "s-2" },
    }),
  };
  const legacy = normalizeActivityConversation([], ticket.events);
  equal(legacy.posts.has("post:100"), false);
});

Deno.test("malformed author/reply remains explicitly unknown without losing independently valid identity", () => {
  const { ticket } = activityWireFixture();
  ticket.events[0].attributes.conversation_author = "broken-json";
  ticket.events[1].attributes.reply_to = " ";
  const conversation = normalizeActivityConversation(null, ticket.events);
  equal([...conversation.invalidPosts!], ["post:100", "post:101"]);
  equal(conversation.posts.has("post:100"), false);
  equal(conversation.posts.get("post:101"), {
    author: { kind: "subject", subject_id: "s-1" },
    replyTo: null,
  });
});
