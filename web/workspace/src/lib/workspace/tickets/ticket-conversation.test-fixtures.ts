import type { TicketDetail } from "#lib/generated/ticket-api.ts";
import { fixtureDetail, fixturePost } from "../home/dashboard.test-fixtures.ts";

export function conversationFixture() {
  const ticket: TicketDetail = fixtureDetail("T-960");
  ticket.events = [
    fixturePost("Can you check the frontend?", {
      is_initial: false,
      event_ref: "post:100",
      sequence: 100,
      author: "Mika",
    }),
    fixturePost("The frontend patch is ready.", {
      is_initial: false,
      event_ref: "post:101",
      sequence: 101,
      author: "Producer",
      attributes: {
        conversation_author: JSON.stringify({ kind: "subject", subject_id: "s-1" }),
        reply_to: "post:3-outside-range",
      },
    }),
    fixturePost("Result with linked validation, not a completion judgment", {
      is_initial: false,
      event_ref: "post:102",
      sequence: 102,
      kind: "implementation_report",
      author: "worker:old/body",
      author_worker_key: "W-42",
    }),
  ];
  ticket.event_count = 103;
  ticket.assignment_tracking = [{
    assignment_id: "assignment-1",
    role: "orchestrator",
    ticket_id: ticket.id,
    workspace_id: "team",
    assigned_at: "2026-01-01T00:00:00Z",
    assigned_by: "owner",
    current: true,
    principal: { kind: "subject", subject_id: "s-1" },
    last_event_id: "tracking-1",
    updated_at: "2026-01-02T00:00:00Z",
    tracking: { status: "inprogress", progress: "Inspecting the view", result: null },
  }];
  const directory = {
    candidates: [
      { kind: "user", account_id: "u-1", display_name: "Mika" },
      { kind: "subject", subject_id: "s-1", display_name: "Producer" },
      { kind: "subject", subject_id: "s-2", display_name: "Designer" },
    ],
    next_cursor: null,
  };
  return { ticket, directory };
}
