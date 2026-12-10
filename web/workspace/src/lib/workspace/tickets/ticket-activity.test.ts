declare const Deno: { test(name: string, fn: () => void): void };
function assertEquals(actual: unknown, expected: unknown): void {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(
      `Expected ${JSON.stringify(expected)}, received ${
        JSON.stringify(actual)
      }`,
    );
  }
}
function assertStringIncludes(actual: string, expected: string): void {
  if (!actual.includes(expected)) {
    throw new Error(`Expected ${actual} to include ${expected}`);
  }
}
import { parseTicketDetail } from "#lib/workspace/api/ticket-browser.ts";
import { activityKindLabel, projectTicketActivity } from "./ticket-activity.ts";
import { activityFixture } from "./ticket-activity.test-fixtures.ts";
import { fixturePost } from "../home/dashboard.test-fixtures.ts";

Deno.test("parsed posts and normalized members retain stable identities, reply origin, edits and participation-only unknown", () => {
  const { ticket: input, conversation } = activityFixture();
  const ticket = parseTicketDetail(input);
  const sources = projectTicketActivity(ticket, ticket.events, conversation);
  assertEquals(
    sources.filter((s) => s.actor === "Mika").map((s) => s.kind).sort(),
    ["comment", "participation"],
  );
  const reply = sources.find((s) => s.kind === "reply")!;
  assertEquals([
    reply.actor,
    reply.actorKind,
    reply.postRef,
    reply.replyTo,
    reply.at,
    reply.editedAt,
  ], [
    "Producer",
    "subject",
    "post:101",
    "post:3-outside-range",
    "2026-09-28T02:00:00Z",
    "2026-09-28T03:00:00Z",
  ]);
  const participant = sources.find((s) => s.actor === "Designer")!;
  assertEquals([participant.kind, participant.at, participant.postRef], [
    "participation",
    null,
    null,
  ]);
  assertStringIncludes(participant.excerpt, "Current activity unknown");
  const report = sources.find((s) => s.kind === "self_report")!;
  assertEquals(report.at, "2026-01-02T00:00:00Z");
  assertEquals(
    activityKindLabel(report),
    "Last self-report (not live activity)",
  );
  assertEquals(sources[0].actor, "W-42");
  assertStringIncludes(
    activityKindLabel(sources[0]),
    "not independently verified",
  );
});

Deno.test("old self-report, replaced body provenance, related Workers and ACK never become current processing evidence", () => {
  const { ticket, conversation } = activityFixture();
  const row = ticket.assignment_tracking[0];
  row.current = false;
  row.release = {
    action: "replaced",
    actor: "owner",
    at: "2026-09-28T00:00:00Z",
    event_id: "release",
  };
  ticket.events.push(
    fixturePost("Runtime accepted", {
      is_initial: false,
      event_ref: "ack",
      sequence: 103,
      kind: "notification_ack",
      author: "worker:now/running",
    }),
  );
  const sources = projectTicketActivity(ticket, ticket.events, conversation);
  const report = sources.find((s) => s.kind === "self_report")!;
  assertEquals(activityKindLabel(report), "Past delegation · last self-report");
  assertEquals(sources.some((s) => s.postRef === "ack"), false);
  assertEquals(sources.some((s) => s.actor === "W-7"), false);
  // 現本体の照会も推定もなく、旧Workerの結果はその投稿元に残す。
  assertEquals(sources.find((s) => s.postRef === "post:102")?.actor, "W-42");
  const legacy = projectTicketActivity(ticket, ticket.events);
  assertEquals(
    legacy.find((s) => s.postRef === "post:101")?.actorKind,
    "recorded",
  );
});

Deno.test("bounded missing/unknown evidence is not empty success and outside-range result excerpts deduplicate by stable ref", () => {
  const { ticket } = activityFixture();
  ticket.assignment_tracking.push({
    ...ticket.assignment_tracking[0],
    assignment_id: "other-ticket",
    ticket_id: "wrong-ticket",
  });
  ticket.implementation_reports = [
    {
      event_ref: "post:102",
      sequence: 102,
      kind: "implementation_report",
      author: "worker:old/body",
      at: null,
      excerpt: "Duplicate",
    },
    {
      event_ref: "post:2",
      sequence: 2,
      kind: "implementation_report",
      author: null,
      at: null,
      excerpt: "🚀".repeat(300),
    },
  ];
  const sources = projectTicketActivity(ticket, ticket.events);
  assertEquals(sources.filter((s) => s.postRef === "post:102").length, 1);
  assertEquals(sources.some((s) => s.key === "handling:other-ticket"), false);
  const unknown = sources.find((s) => s.postRef === "post:2")!;
  assertEquals(
    [unknown.actor, unknown.at, Array.from(unknown.excerpt).length],
    ["Unknown author", null, 181],
  );
});
