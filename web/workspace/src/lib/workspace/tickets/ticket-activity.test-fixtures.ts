import type {
  TicketAssignmentTrackingProjection,
  TicketDetail,
} from "#lib/generated/ticket-api.ts";
import { fixtureDetail, fixturePost } from "../home/dashboard.test-fixtures.ts";
import type { ActivityConversation } from "./ticket-activity.ts";

// 正規化された会話interfaceのfixture。T947 Backendの保存・認可・配送を模倣するAPIではない。
export function activityFixture(): {
  ticket: TicketDetail;
  conversation: ActivityConversation;
} {
  const ticket: TicketDetail = fixtureDetail("T-948");
  const user = { kind: "user", account_id: "u-1" } as const;
  const otherUser = { kind: "user", account_id: "u-2" } as const;
  const subject = { kind: "subject", subject_id: "s-1" } as const;
  const otherSubject = { kind: "subject", subject_id: "s-2" } as const;
  ticket.events = [
    fixturePost("Can you check the frontend?", {
      is_initial: false,
      event_ref: "post:100",
      sequence: 100,
      author: "user:u-1",
    }),
    fixturePost("The frontend patch is ready; live sync is not connected.", {
      is_initial: false,
      event_ref: "post:101",
      sequence: 101,
      author: "subject:s-1",
      at: "2026-09-28T02:00:00Z",
      edited_at: "2026-09-28T03:00:00Z",
    }),
    fixturePost("Result with linked validation, not a completion judgment", {
      is_initial: false,
      event_ref: "post:102",
      sequence: 102,
      author: "worker:old/body",
      author_worker_key: "W-42",
      kind: "implementation_report",
      at: "2026-09-28T04:00:00Z",
    }),
  ];
  ticket.event_count = 103;
  const report: TicketAssignmentTrackingProjection = {
    assignment_id: "assignment-1",
    role: "orchestrator",
    ticket_id: ticket.id,
    workspace_id: "team",
    assigned_at: "2026-01-01T00:00:00Z",
    assigned_by: "owner",
    current: true,
    principal: subject,
    last_event_id: "tracking-1",
    updated_at: "2026-01-02T00:00:00Z",
    tracking: {
      status: "inprogress",
      progress: "Old report: inspecting the view",
      result: null,
    },
  };
  ticket.assignment_tracking = [report];
  return {
    ticket,
    conversation: {
      members: [
        { principal: user, label: "Mika" },
        { principal: otherUser, label: "Mika" },
        { principal: subject, label: "Producer" },
        { principal: otherSubject, label: "Designer" },
      ],
      posts: new Map([
        ["post:100", { author: user, replyTo: null }],
        ["post:101", { author: subject, replyTo: "post:3-outside-range" }],
      ]),
    },
  };
}
