declare const Deno: {
  test(name: string, fn: () => Promise<void> | void): void;
};

import type { TicketBrowseQueryResponse } from "#lib/generated/ticket-api.ts";
import { loadJson } from "./http.ts";
import { fixturePost, fixtureDetail as migratedTicketFixture } from "../home/dashboard.test-fixtures.ts";
import { mergeRequestListFixture as currentMRListFixture, mergeRequestFindingsFixture } from "../merge-request.test-fixtures.ts";
import {
  TICKET_BROWSER_API_LOAD_POLICY,
  parseTicketEvent,
  parseTicketRelatedWorkersResponse,
  parseTicketQueryResponse,
  parseAssignmentTrackingProjection,
  parseMergeRequestDetailResponse,
  parseMergeRequestListResponse,
  parseTicketDetail,
  parseTicketListResponse,
  parseTicketBrowseQueryResponse,
  parseTicketRecordRef,
  parseTicketRoleAssignmentMutationResponse,
  parseTicketSummary,
} from "./ticket-browser.ts";

function assertEquals(actual: unknown, expected: unknown): void {
  const actualJson = JSON.stringify(actual);
  const expectedJson = JSON.stringify(expected);
  if (actualJson !== expectedJson) {
    throw new Error(`Expected ${expectedJson}, received ${actualJson}`);
  }
}

function assertThrows(operation: () => unknown, message: string): void {
  try {
    operation();
  } catch (error) {
    if (error instanceof Error && error.message.includes(message)) return;
    throw error;
  }
  throw new Error(`Expected operation to throw: ${message}`);
}

const page = {
  has_more: false,
  limit: 30,
  next_cursor: null,
  returned: 1,
  sort: "updated_desc",
  source_limit: null,
  source_truncated: false,
};

function browseFixture(): TicketBrowseQueryResponse {
  return {
    record_authority: "sqlite",
    state_totals: { open: 40, closed: 1000 },
    pagination: null,
    page: { ...page, has_more: true, next_cursor: "opaque-cursor" },
    items: [{
      id: "ticket-id", resource_key: "T-1", title: "Minimal browse row",
      state: "open", updated_at: null, tags: [], current_closure: null,
      assignment_tracking: [],
    }],
  };
}

Deno.test("Ticket sent input is optional-nullable and remains separate from the current edited body", () => {
  const post = fixturePost("Current edited body");
  for (const value of [undefined, null]) {
    const parsed = parseTicketEvent({ ...post, sent_input: value });
    assertEquals(parsed.sent_input, undefined);
    assertEquals(parsed.body, "Current edited body");
  }
  const sent = { assignment_id: "assignment-original", body: "Original sent body", body_truncated: true };
  const parsed = parseTicketEvent({ ...post, sent_input: sent });
  assertEquals(parsed.sent_input, sent);
  assertEquals(parsed.body, "Current edited body");
  assertThrows(() => parseTicketEvent({ ...post, sent_input: { ...sent, body_truncated: "yes" } }), "body_truncated");
});

Deno.test("Ticket browse accepts the generated minimal row and preserves cursor metadata without enriched query fields", () => {
  const fixture = browseFixture();
  const parsed = parseTicketBrowseQueryResponse(fixture);
  assertEquals(parsed, { state_totals: fixture.state_totals, pagination: null, page: fixture.page, record_authority: "sqlite", items: fixture.items });
  for (const field of ["evidence", "merge_requests", "content_digest", "snippet", "blocker_count", "current_worker"]) {
    assertEquals(field in parsed.items[0], false);
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: [{ ...fixture.items[0], [field]: null }] }), "unknown field");
  }
  assertEquals(parseTicketBrowseQueryResponse({ ...fixture, items: [], page: { ...page, returned: 0 } }).items, []);
});

Deno.test("Ticket browse preserves case, tags and self-reported handling independently", () => {
  const fixture = browseFixture();
  const assignment = {
    workspace_id: "workspace-a", ticket_id: "ticket-id", assignment_id: "delegation-1",
    role: "orchestrator", principal: { kind: "workspace_agent", agent_key: "workspace-orchestrator" },
    assigned_by: "user:alice", assigned_at: "2026-10-15T00:00:00Z", current: true,
    release: null, last_event_id: "event-1", updated_at: null, migration_diagnostic: null,
    tracking: { status: "done", waiting_reason: null, progress: "Investigated", next_action: "Human decision", result: "Options returned" },
  };
  for (const state of ["open", "closed"]) {
    const row = parseTicketBrowseQueryResponse({
      ...fixture,
      items: [{ ...fixture.items[0], state, tags, current_closure: state === "closed" ? closure : null, assignment_tracking: [assignment] }],
    }).items[0];
    assertEquals(row.state, state);
    assertEquals(row.tags, tags);
    for (const [field, expected] of Object.entries(assignment)) {
      assertEquals((row.assignment_tracking[0] as unknown as Record<string, unknown>)[field], expected);
    }
    assertEquals(row.current_closure, state === "closed" ? closure : null);
  }
  assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: [{ ...fixture.items[0], assignment_tracking: [{ ...assignment, tracking: { status: "running" } }] }] }), "status is invalid");
});

Deno.test("Ticket browse rejects missing required fields, legacy states and malformed row values", () => {
  const fixture = browseFixture();
  for (const field of ["id", "resource_key", "title", "state", "tags", "assignment_tracking"]) {
    const row: Record<string, unknown> = { ...fixture.items[0] };
    delete row[field];
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: [row] }), `items[0].${field}`);
  }
  for (const [field, value] of [
    ["id", 1], ["title", false], ["state", "done"], ["state", "queued"],
    ["updated_at", 7], ["tags", null], ["tags", [{ ...tags[0], id: " " }]],
    ["assignment_tracking", {}], ["current_closure", { ...closure, reason: "done" }],
  ] as const) {
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: [{ ...fixture.items[0], [field]: value }] }), `items[0].${field}`);
  }
});

Deno.test("Ticket browse validates envelope, pagination and collection bounds", () => {
  const fixture = browseFixture();
  for (const field of ["items", "page", "record_authority", "state_totals", "pagination"]) {
    const wire: Record<string, unknown> = { ...fixture };
    delete wire[field];
    assertThrows(() => parseTicketBrowseQueryResponse(wire), `response.${field}`);
  }
  assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, unexpected: true }), "unknown field");
  for (const [field, value] of [["has_more", "yes"], ["next_cursor", 42], ["limit", -1], ["returned", 1.5], ["source_truncated", null]] as const) {
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, page: { ...fixture.page, [field]: value } }), `page.${field}`);
  }
  assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, page: { ...fixture.page, extra: true } }), "unknown field");
  assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: Array(4097).fill(fixture.items[0]) }), "items exceeds its item limit");
  assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, items: [{ ...fixture.items[0], title: "x".repeat(262145) }] }), "title exceeds its length limit");
});

Deno.test("Ticket browse load diagnostics identify the malformed field without exposing row content", async () => {
  const fixture = browseFixture();
  const result = await loadJson(
    (async () => Response.json({ ...fixture, items: [{ ...fixture.items[0], title: "PRIVATE_TITLE", tags: null }] })) as typeof fetch,
    "/api/w/workspace-a/tickets/browse", { method: "POST" },
    parseTicketBrowseQueryResponse, TICKET_BROWSER_API_LOAD_POLICY,
  );
  assertEquals(result.data, null);
  assertEquals(result.error, "Ticket Browser API: Ticket browse response.items[0].tags must be an array");
  assertEquals(result.error?.includes("PRIVATE_TITLE"), false);
});

Deno.test("Ticket post parser preserves author and edit metadata independently of pagination", () => {
  const initial = fixturePost("Current initial post", { edited_at: "2026-10-13T10:00:00Z", edited_by: "Rin" });
  const parsed = parseTicketDetail({ ...ticketDetailFixture(), initial_post: initial, events: [], event_page: { ...page, returned: 0, has_more: true } });
  assertEquals(parsed.initial_post.author, initial.author);
  assertEquals(parsed.initial_post.at, initial.at);
  assertEquals(parsed.initial_post.edited_at, initial.edited_at);
  assertEquals(parsed.initial_post.edited_by, "Rin");
  assertEquals(parsed.initial_post.body_digest, initial.body_digest);
  assertEquals(parsed.initial_post.is_initial, true);
  assertEquals(parsed.created_by, null);
  assertEquals(parsed.events, []);
});

Deno.test("Ticket post parser keeps retained Worker keys separate from audit identities in all read shapes", () => {
  const post = fixturePost("Worker post", {
    author: "worker:runtime-a/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a", author_worker_key: "W-1000",
    edited_by: "worker:runtime-b/01a20e6d-0ec3-7ef3-933c-ccc80d10f03a", edited_by_worker_key: "W-1001",
    edited_at: "2026-10-13T10:00:00Z",
  });
  const parsed = parseTicketEvent(JSON.parse(JSON.stringify(post)));
  assertEquals(parsed.author, post.author);
  assertEquals(parsed.author_worker_key, "W-1000");
  assertEquals(parsed.edited_by, post.edited_by);
  assertEquals(parsed.edited_by_worker_key, "W-1001");
  const detail = parseTicketDetail({ ...ticketDetailFixture(), initial_post: post, events: [{ ...post, is_initial: false, author_worker_key: null }] });
  assertEquals(detail.initial_post, parsed);
  assertEquals(detail.events[0].author_worker_key, null);
  assertEquals(detail.events[0].author, post.author);
  for (const field of ["author_worker_key", "edited_by_worker_key"]) {
    assertThrows(() => parseTicketEvent({ ...post, [field]: 1000 }), field);
  }
});

Deno.test("Ticket post parser rejects absent safety fields and unknown wire fields", () => {
  for (const field of ["is_initial", "body_digest", "body_truncated", "editable", "author_worker_key", "edited_by_worker_key"]) {
    const wire: Record<string, unknown> = { ...fixturePost("Post") };
    delete wire[field];
    assertThrows(() => parseTicketEvent(wire), field);
  }
  assertThrows(() => parseTicketEvent({ ...fixturePost("Post"), editable: "yes" }), "editable");
  assertThrows(() => parseTicketEvent({ ...fixturePost("Post"), edited_by: 7 }), "edited_by");
  assertThrows(() => parseTicketEvent({ ...fixturePost("Post"), surprise: true }), "unknown field");
  const detail: Record<string, unknown> = { ...ticketDetailFixture() };
  delete detail.initial_post;
  assertThrows(() => parseTicketDetail(detail), "initial_post");
});

Deno.test("Ticket load diagnostics retain the failed field without leaking response contents", async () => {
  const secret = "PRIVATE_RESPONSE_TEXT";
  const wire: Record<string, unknown> = { ...ticketDetailFixture(), body: secret };
  delete wire.initial_post;
  const load = (payload: unknown) => loadJson(
    (async () => Response.json(payload)) as typeof fetch,
    "/api/w/workspace-a/tickets/T-1",
    undefined,
    parseTicketDetail,
    TICKET_BROWSER_API_LOAD_POLICY,
  );
  const missing = await load(wire);
  assertEquals(missing.data, null);
  assertEquals(missing.error, "Ticket Browser API: Ticket detail.initial_post must be an object");
  assertEquals(missing.status, undefined);
  const unknown = await load({ ...ticketDetailFixture(), [secret]: true });
  assertEquals(unknown.error, "Ticket Browser API: Ticket detail contains unknown field");
  const nested = ticketDetailFixture();
  const malformed = await load({ ...nested, initial_post: { ...nested.initial_post, attributes: { [secret]: 5 } } });
  assertEquals(malformed.error, "Ticket Browser API: Ticket detail.initial_post.attributes value must be a string");
  for (const result of [missing, unknown, malformed]) {
    assertEquals(result.error?.includes(secret), false);
  }
});

Deno.test("Ticket Browser parser accepts the generated Ticket list shape", () => {
  const parsed = parseTicketListResponse({
    workspace_id: "workspace-a",
    limit: 30,
    items: [{
      id: "ticket-id",
      resource_key: "T-1",
      title: "Ticket",
      tags: [],
      state: "open",
      priority: "P2",
      updated_at: null,
      queued_by: null,
      queued_at: null,
      workspace_action_priority: "ready",
      record_source: "sqlite",
    }],
    page,
    invalid_records: [],
    record_authority: "sqlite",
  });
  assertEquals(parsed.items[0]?.resource_key, "T-1");
});

Deno.test("Ticket Browser parser rejects unknown fields and out-of-range limits", () => {
  const fixture = {
    workspace_id: "workspace-a",
    limit: 30,
    items: [],
    page: { ...page, returned: 0 },
    invalid_records: [],
    record_authority: "sqlite",
  };
  assertThrows(
    () => parseTicketListResponse({ ...fixture, stale: true }),
    "unknown field",
  );
  assertThrows(
    () => parseTicketListResponse({ ...fixture, limit: 1001 }),
    "0 through 1000",
  );
});

Deno.test("Ticket Browser keeps historical assignment responses independently of related Worker records", () => {
  const assignment = {
    assigned_at: "2026-10-06T00:00:00Z",
    assigned_by: "user-1",
    assignment_id: "assignment-1",
    principal: {
      kind: "worker",
      runtime_id: "runtime-1",
      worker_id: "worker-1",
    },
    role: "worker",
    ticket_id: "ticket-id",
    workspace_id: "workspace-a",
  };
  assertEquals(
    parseTicketRoleAssignmentMutationResponse({
      assignment,
      ticket_id: "ticket-id",
      workspace_id: "workspace-a",
    }).assignment,
    assignment,
  );
});

function ticketDetailFixture() {
  return {
    action_eligibility: {
      blockers: [],
      can_assign_orchestrator: false,
      can_queue: false,
      can_set_parent: false,
      can_start_manual_worker: false,
      can_unassign_orchestrator: false,
      queue_tickets: [],
    },
    artifact_count: 0,
    artifacts: [],
    assignment_diagnostics: [],
    assignment_tracking: [],
    assignments: [],
    closure_history: [],
    closure_operation_key: null,
    current_closure: null,
    legacy_handoff: null,
    created_by: null,
    initial_post: fixturePost("Body"),
    body: "Body",
    body_truncated: false,
    related_workers: { workspace_id: "workspace-a", ticket_id: "ticket-id", items: [], next_cursor: null },
    event_count: 0,
    event_page: { ...page, returned: 0 },
    events: [],
    evidence: {
      approved_current_subject: false,
      complete_for_integration: false,
      has_commit: false,
      has_current_subject_ref: false,
      has_merge_request: false,
      has_review_request: false,
      missing: [],
      review_after_rescope: false,
      review_status: null,
      unresolved_request_changes: false,
    },
    id: "ticket-id",
    parent_link: {
      ticket_id: "ticket-id",
      observation: { parent_ticket_id: null, last_operation_key: null },
      parent: null,
    },
    implementation_reports: [],
    content_digest: "a".repeat(64),
    merge_request: null,
    merge_requests: [],
    priority: "P2",
    queued_at: null,
    queued_by: null,
    readiness: null,
    record_source: "sqlite",
    relations: { blockers: [], incoming: [], notices: [], outgoing: [] },
    resolution: null,
    resource_key: "T-1",
    risk_flags: [],
    state: "open",
    tags: [],
    targets: [
      {
        repository_key: "docs",
        ref_selector: "main",
        access: "read_only",
      },
      {
        repository_key: "main",
        ref_selector: "develop",
        access: "read_write",
      },
    ],
    title: "Ticket",
  };
}

Deno.test("Ticket Browser keeps self-reported delegation independent of case and Worker state", () => {
  const tracking = {
    workspace_id: "workspace-a",
    ticket_id: "ticket-id",
    assignment_id: "delegation",
    role: "orchestrator",
    principal: { kind: "workspace_agent", agent_key: "workspace-orchestrator" },
    assigned_by: "workspace-user:alice",
    assigned_at: "2026-01-01T00:00:00Z",
    release: null,
    current: true,
    last_event_id: "report-event",
    updated_at: null,
    migration_diagnostic: null,
    tracking: {
      status: "done",
      waiting_reason: null,
      progress: "Investigated",
      next_action: "Human decision",
      result: "Alternatives returned",
    },
  };
  for (const state of ["open", "closed"]) {
    const parsed = parseTicketDetail({
      ...ticketDetailFixture(),
      state,
      assignment_tracking: [tracking],
    });
    assertEquals(parsed.assignment_tracking[0]?.tracking?.status, "done");
    assertEquals(parsed.assignment_tracking[0]?.last_event_id, "report-event");
    assertEquals(parsed.state, state);
    assertEquals(parsed.related_workers.items, []);
  }
  assertThrows(
    () =>
      parseTicketDetail({
        ...ticketDetailFixture(),
        assignment_tracking: [{
          ...tracking,
          tracking: { ...tracking.tracking, status: "running" },
        }],
      }),
    ".status is invalid",
  );
});

Deno.test("Ticket Browser parser accepts target collections and rejects singular target authority", () => {
  const fixture = ticketDetailFixture();
  const parsed = parseTicketDetail(fixture);
  assertEquals(parsed.targets.length, 2);
  assertEquals(parsed.targets[0]?.repository_key, "docs");
  assertEquals(parsed.targets[0]?.access, "read_only");
  assertEquals(parsed.targets[1]?.repository_key, "main");
  assertEquals(parsed.targets[1]?.access, "read_write");
  assertThrows(
    () =>
      parseTicketDetail({
        ...fixture,
        targets: [{ ...fixture.targets[0], access: "write" }],
      }),
    "targets[0].access is invalid",
  );
  assertThrows(
    () =>
      parseTicketDetail({
        ...fixture,
        repository_key: "main",
        ref_selector: "develop",
      }),
    "unknown field",
  );
});

const mergeRequestSummary = {
  merge_request_id: "mr-1",
  repository_key: "main",
  state: { kind: "integration", started_by: "approval-1" },
  selector_from: "work/T-1",
  selector_to: "develop",
  updated_at: "2026-10-08T00:00:00Z",
  current_subject_ref: "source-1",
  source_ref_observation: { status: "observed" },
  integration_evidence_error: null,
  review_status: "approved",
  review_subject_ref: "source-1",
  review_requested_at: null,
  review_submitted_at: null,
  review_excerpt: null,
};

Deno.test("MR list preserves current ownership without deriving phase", () => {
  const item = currentMRListFixture();
  const page = { items: [item], next_cursor: "next" };
  const parsed = parseMergeRequestListResponse(page).items[0];
  assertEquals(parsed.worker_assignment, item.worker_assignment);
  assertEquals(parsed.worker_resource_key, "W-2");
  assertEquals(parsed.summary.state.kind, "integration");
  item.worker_assignment!.worker = null;
  item.worker_resource_key = null;
  const released = parseMergeRequestListResponse(page).items[0];
  assertEquals(released.worker_assignment?.worker, null);
  assertEquals(released.worker_resource_key, null);
  for (const field of ["worker_assignment", "worker_resource_key"]) {
    const missing = { ...item } as Record<string, unknown>;
    delete missing[field];
    assertThrows(() => parseMergeRequestListResponse({ items: [missing] }), field);
  }
});

function mergeRequestListFixture(summary: unknown) {
  return {
    items: [{ summary, worker_assignment: null, worker_resource_key: null, ticket_ids: ["ticket-id"], thread_event_count: 2 }],
    next_cursor: null,
  };
}

Deno.test("Merge Request summaries preserve live observation and immutable merged evidence separately", () => {
  for (
    const summary of [
      mergeRequestSummary,
      {
        ...mergeRequestSummary,
        current_subject_ref: null,
        source_ref_observation: {
          status: "unavailable",
          code: "repository_unavailable",
        },
        review_status: "pending",
      },
      {
        ...mergeRequestSummary,
        state: { kind: "completed", completion: {kind: "legacy", merge_event_id: "merge-1"} },
        source_ref_observation: { status: "not_required" },
      },
      {
        ...mergeRequestSummary,
        state: { kind: "completed", completion: {kind: "legacy", merge_event_id: "merge-1"} },
        source_ref_observation: { status: "not_required" },
        integration_evidence_error: "approval_event_missing",
        review_status: "none",
      },
    ]
  ) {
    const listed = parseMergeRequestListResponse(
      mergeRequestListFixture(summary),
    );
    const detailed = parseTicketDetail({
      ...ticketDetailFixture(),
      merge_requests: [summary],
      merge_request: summary,
    });
    for (
      const parsed of [
        listed.items[0]?.summary,
        detailed.merge_requests[0],
        detailed.merge_request,
      ]
    ) {
      assertEquals(
        parsed?.source_ref_observation,
        summary.source_ref_observation,
      );
      assertEquals(parsed?.current_subject_ref, summary.current_subject_ref);
      assertEquals(
        parsed?.integration_evidence_error,
        summary.integration_evidence_error,
      );
      assertEquals(parsed?.review_subject_ref, summary.review_subject_ref);
    }
  }
});

Deno.test("Merge Request summaries reject missing and malformed tagged source observations", () => {
  for (
    const [observation, message] of [
      [undefined, "source_ref_observation must be an object"],
      [null, "source_ref_observation must be an object"],
      ["observed", "source_ref_observation must be an object"],
      [{ status: "unknown" }, "status is invalid"],
      [{ status: "unavailable" }, "code must be a string"],
      [{ status: "unavailable", code: 42 }, "code must be a string"],
      [
        { status: "unavailable", code: "x".repeat(262_145) },
        "code exceeds its length limit",
      ],
      [{ status: "observed", code: "stale" }, "unknown field"],
      [{ status: "not_required", code: "stale" }, "unknown field"],
      [
        { status: "unavailable", code: "missing", extra: true },
        "unknown field",
      ],
    ] as const
  ) {
    assertThrows(
      () =>
        parseMergeRequestListResponse(mergeRequestListFixture({
          ...mergeRequestSummary,
          source_ref_observation: observation,
        })),
      message,
    );
  }
});

Deno.test("Merge Request summaries require a nullable bounded integration evidence error", () => {
  for (
    const [error, message] of [
      [undefined, "integration_evidence_error must be a string"],
      [false, "integration_evidence_error must be a string"],
      [
        "x".repeat(262_145),
        "integration_evidence_error exceeds its length limit",
      ],
    ] as const
  ) {
    assertThrows(
      () =>
        parseMergeRequestListResponse(mergeRequestListFixture({
          ...mergeRequestSummary,
          integration_evidence_error: error,
        })),
      message,
    );
  }
});

Deno.test("closed Ticket state is preserved when current requirement evidence is incomplete", () => {
  const fixture = ticketDetailFixture();
  const parsed = parseTicketDetail({
    ...fixture,
    state: "closed",
    evidence: { ...fixture.evidence, missing: ["review_after_rescope"] },
    merge_requests: [{
      ...mergeRequestSummary,
      state: { kind: "completed", completion: {kind: "legacy", merge_event_id: "merge-1"} },
      source_ref_observation: { status: "not_required" },
    }],
  });
  assertEquals(parsed.state, "closed");
  assertEquals(parsed.evidence.complete_for_integration, false);
  assertEquals(parsed.merge_requests[0]?.review_status, "approved");
});

Deno.test("Ticket Browser parser validates Ticket create responses", () => {
  const parsed = parseTicketRecordRef({
    id: "ticket-id",
    resource_key: "T-1",
    slug: "ticket",
    status: "Open",
  });
  assertEquals(parsed.resource_key, "T-1");
  assertThrows(
    () => parseTicketRecordRef({ ...parsed, status: "open" }),
    "status is invalid",
  );
});

Deno.test("Ticket migration origin remains optional and rejects incomplete metadata", () => {
  const fixture = migratedTicketFixture();
  assertEquals(parseTicketDetail(fixture).migration_origin, undefined);
  assertEquals(parseTicketDetail({ ...fixture, migration_origin: null }).migration_origin, null);
  const origin = { objective_id: "original-id", resource_key: "O-17", state: "paused", created_at: "original-created", updated_at: "original-updated" };
  assertEquals(parseTicketDetail({ ...fixture, migration_origin: origin }).migration_origin, origin);
  assertThrows(() => parseTicketDetail({ ...fixture, migration_origin: { resource_key: "O-17" } }), "must be a string");
});

function mergeRequestDetailFixture() {
  return {
    worker_resource_key: null,
    worker_assignment: null,

    view: "detail",
    summary: {
      review_status: "pending",
      review: null,
      latest_review_subject_ref: "abc123",
      latest_event: { event_id: "event-1", sequence: 1 },
      thread_event_count: 1,
      readiness: { ready: false, blockers: ["review_missing"], subject_ref: "abc123" },
    },
    event_page: { omitted: false, has_more: false, next_after: null, limit: 100 },
    workspace_id: "workspace-a",
    merge_request_id: "mr-1",
    repository_key: "main",
    state: {kind: "implementation"},
    selector_from: "work/T-1",
    selector_to: "develop",
    ticket_ids: ["ticket-id"],
    created_at: "2026-09-22T00:00:00Z",
    updated_at: "2026-09-22T00:00:00Z",
    thread: [{
      kind: "review_requested",
      event_id: "event-1",
      sequence: 1,
      subject_ref: "abc123",
      ticket_content_digest: "b".repeat(64),
      ticket_merge_request_subjects: [
        { merge_request_id: "mr-1", subject_ref: "abc123" },
      ],
      requested_by: { runtime_id: "runtime-a", worker_id: "worker-a" },
      reviewer: { runtime_id: "runtime-a", worker_id: "reviewer-a" },
      created_at: "2026-09-22T00:00:00Z",
    }],
    source: {
      status: "resolved",
      ref: "abc123",
      observed_at: "2026-09-22T00:00:00Z",
    },
    target: {
      status: "resolved",
      ref: "def456",
      observed_at: "2026-09-22T00:00:00Z",
    },
    linked_tickets: [{ ticket_id: "ticket-id", key: "T-1" }],
  };
}

Deno.test("MR show includes assignment CAS without thread history", () => {
  const worker = { runtime_id: "runtime-a", worker_id: "worker-a" };
  const assignment = {
    event_id: "owner-event", sequence: 3, operation_id: "owner-op",
    previous_operation_id: null, worker, assigned_by: worker,
    created_at: "2026-09-22T00:00:00Z",
  };
  for (const view of ["summary", "detail"]) {
    for (const worker_assignment of [null, assignment, { ...assignment, worker: null }]) {
      const input = { ...mergeRequestDetailFixture(), view, thread: [], worker_assignment };
      const parsed = parseMergeRequestDetailResponse(input);
      assertEquals(parsed.worker_assignment, worker_assignment);
    }
  }
  for (const fields of [
    { worker_assignment: undefined },
    { worker_assignment: { ...assignment, operation_id: 7 } },
    { worker_assignment: { ...assignment, worker: undefined } },
  ]) {
    assertThrows(() => parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), ...fields }), "Merge Request detail");
  }
});

Deno.test("Ticket Browser parser validates the canonical Merge Request thread", () => {
  const parsed = parseMergeRequestDetailResponse(mergeRequestDetailFixture());
  assertEquals(parsed.thread[0]?.kind, "review_requested");
  assertEquals(parsed.summary.review_status, "pending");
  assertEquals(parsed.summary.latest_event?.event_id, "event-1");
  assertThrows(
    () => parseMergeRequestDetailResponse({ ...parsed, summary: { ...parsed.summary, review_status: "invented" } }),
    "review_status is invalid",
  );
  assertThrows(
    () => parseMergeRequestDetailResponse({ ...parsed, event_page: { ...parsed.event_page, next_after: -1 } }),
    "next_after",
  );
  assertThrows(
    () =>
      parseMergeRequestDetailResponse({
        ...parsed,
        thread: [{ ...parsed.thread[0], unexpected: true }],
      }),
    "unknown field",
  );
});

// Exercise the shared decoder through the actual list, Ticket and MR read boundaries.
const lifecycleProjectionParsers = [
  (fields: Record<string, unknown>) => parseMergeRequestListResponse(
    mergeRequestListFixture({ ...mergeRequestSummary, ...fields }),
  ).items[0].summary,
  (fields: Record<string, unknown>) => parseTicketDetail({
    ...ticketDetailFixture(), merge_requests: [{ ...mergeRequestSummary, ...fields }],
  }).merge_requests[0],
  (fields: Record<string, unknown>) => parseTicketDetail({
    ...ticketDetailFixture(), merge_request: { ...mergeRequestSummary, ...fields },
  }).merge_request!,
  ...["summary", "detail"].map((view) => (fields: Record<string, unknown>) =>
    parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), view, ...fields })),
];

Deno.test("MR projections preserve lifecycle variant evidence independently of review", () => {
  for (const parse of lifecycleProjectionParsers) {
    for (const state of [
      {kind: "implementation"},
      {kind: "integration", started_by: "first-review"},
      {kind: "completed", completion: {kind: "published", started_by: "first-review", merge_event_id: "merge-1"}},
      {kind: "completed", completion: {kind: "legacy", merge_event_id: null}},
      {kind: "completed", completion: {kind: "legacy", merge_event_id: "legacy-merge"}},
      {kind: "completed", completion: {kind: "legacy"}},
      {kind: "canceled", from: {kind: "implementation"}},
      {kind: "canceled", from: {kind: "integration", started_by: "first-review"}},
      {kind: "canceled", from: {kind: "legacy"}},
    ]) {
      const parsed = parse({state});
      assertEquals(parsed.state, state);
      assertEquals("phase" in parsed, false);
      assertEquals("integration_started_by" in parsed, false);
    }
  }
  for (const review_status of ["none", "pending", "request_changes", "approved"]) {
    const fixture = mergeRequestDetailFixture();
    const parsed = parseMergeRequestDetailResponse({
      ...fixture, state: {kind: "integration", started_by: "first-review"},
      summary: {...fixture.summary, review_status},
    });
    assertEquals(parsed.state.kind, "integration");
    assertEquals(parsed.summary.review_status, review_status);
    assertEquals(parsed.summary.readiness.ready, false);
  }
});

Deno.test("MR projections reject missing and foreign variant payloads rather than inferring phase", () => {
  for (const parse of lifecycleProjectionParsers) {
    for (const state of [undefined, null, "open", {kind: "unknown"},
      {kind: "closed", from: {kind: "implementation"}},
      {kind: "integration"}, {kind: "integration", started_by: null},
      {kind: "implementation", started_by: "foreign"},
      {kind: "integration", started_by: "review", completion: {}},
      {kind: "completed"}, {kind: "completed", completion: {kind: "published", merge_event_id: "merge"}},
      {kind: "completed", completion: {kind: "legacy", started_by: "guessed"}},
      {kind: "canceled"}, {kind: "canceled", from: {kind: "integration"}},
      ...[null, "published", {}, {kind: "unknown"},
        {kind: "published", started_by: "review"},
        {kind: "published", started_by: "review", merge_event_id: null},
        {kind: "published", started_by: 7, merge_event_id: "merge"},
        {kind: "legacy", merge_event_id: 7},
      ].map((completion) => ({kind: "completed", completion})),
      ...[null, "implementation", {}, {kind: "unknown"},
        {kind: "integration", started_by: null},
        {kind: "integration", started_by: 7},
        {kind: "implementation", started_by: "foreign"},
        {kind: "legacy", started_by: "foreign"},
      ].map((from) => ({kind: "canceled", from})),
    ]) assertThrows(() => parse({state}), ".state");
    for (const fields of [{phase: "integration"}, {integration_started_by: "review"}]) {
      assertThrows(() => parse(fields), "unknown field");
    }
    assertThrows(() => parse({state: {kind: "integration", started_by: "x".repeat(262_145)}}), "started_by exceeds its length limit");
  }
});

Deno.test("MR lifecycle preserves source-specific review and publication evidence", () => {
  const fixture = mergeRequestDetailFixture();
  const request = fixture.thread[0];
  const { requested_by: _, ...reviewBase } = request;
  const review = {
    ...reviewBase, kind: "review", event_id: "review-1", sequence: 2,
    request_event_id: request.event_id, decision: "approve", body: "Reviewed", findings: [],
  };
  const publication = {
    kind: "merge", event_id: "merge-1", sequence: 3, created_at: fixture.updated_at,
    approval_event_id: review.event_id, approved_source_ref: review.subject_ref,
    merged_by: request.requested_by, operation_id: "publish-1",
    resolution: "none", strategy: "fast_forward",
    target_ref_before: "def456", target_ref_after: review.subject_ref,
  };
  const compactReview = {
    event: { event_id: review.event_id, sequence: review.sequence },
    request_event_id: request.event_id, subject_ref: review.subject_ref,
    ticket_content_digest: review.ticket_content_digest, decision: review.decision, findings_count: 0,
  };
  const state = {
    kind: "completed",
    completion: { kind: "published", started_by: review.event_id, merge_event_id: publication.event_id },
  };
  const parsed = parseMergeRequestDetailResponse({
    ...fixture, state, thread: [request, review, publication],
    summary: {
      ...fixture.summary, review_status: "approved", review: compactReview,
      latest_event: { event_id: publication.event_id, sequence: publication.sequence },
      thread_event_count: 3,
    },
  });
  assertEquals(parsed.state, state);
  assertEquals(parsed.summary.review, compactReview);
  const [parsedRequest, parsedReview, parsedPublication] = parsed.thread;
  if (parsedRequest.kind !== "review_requested" || parsedReview.kind !== "review" || parsedPublication.kind !== "merge") {
    throw new Error("Expected source review and publication events");
  }
  assertEquals(parsedRequest.subject_ref, request.subject_ref);
  assertEquals(parsedReview.subject_ref, review.subject_ref);
  assertEquals(parsedReview.request_event_id, request.event_id);
  assertEquals(parsedReview.ticket_merge_request_subjects, request.ticket_merge_request_subjects);
  assertEquals(parsedPublication.approval_event_id, review.event_id);
  assertEquals(parsedPublication.approved_source_ref, review.subject_ref);
  assertEquals(parsedPublication.target_ref_after, publication.target_ref_after);
});

const tags = ["ready", "closed"].map((name) => ({
  workspace_id: "workspace-a",
  id: `tag-${name}`,
  name,
  last_operation_key: `create-${name}`,
  deleted: false,
}));

const closure = {
  operation_key: "close-1",
  reason: "not_planned",
  explanation: "Not planned for this scope.",
  references: [{ kind: "document", target: "result.md" }],
  author: "user:alice",
  at: "2026-10-10T00:00:00Z",
};
const closureHistory = [
  {
    ...closure,
    reason: undefined,
    previous_closure_operation_key: null,
    action: { action: "close", reason: "not_planned" },
  },
  {
    ...closure,
    reason: undefined,
    operation_key: "correct-1",
    previous_closure_operation_key: "close-1",
    action: { action: "correct_closure", reason: { other: "Deferred" } },
  },
  {
    ...closure,
    reason: undefined,
    operation_key: "reopen-1",
    previous_closure_operation_key: "correct-1",
    action: { action: "reopen" },
  },
].map(({ reason: _, ...entry }) => ({
  operation_key: entry.operation_key,
  previous_closure_operation_key: entry.previous_closure_operation_key,
  action: entry.action,
  explanation: entry.explanation,
  references: entry.references,
  author: entry.author,
  at: entry.at,
}));
const legacyHandoff = {
  workflow_state: "done",
  workflow_state_explicit: true,
  status: "Closed",
  queued_by: "workspace-web",
  queued_at: "2026-10-09T00:00:00Z",
  resolution: "Historical result, not a current case state",
};

Deno.test("tags named ready and closed coexist with case judgment and retained reopen history without inferring state", () => {
  const fixture = {
    ...ticketDetailFixture(),
    state: "open",
    tags,
    closure_operation_key: "correct-1",
    current_closure: null,
    closure_history: closureHistory,
    legacy_handoff: legacyHandoff,
  };
  const parsed = parseTicketDetail(fixture);
  assertEquals(parsed.state, "open");
  assertEquals(parsed.closure_operation_key, "correct-1");
  assertEquals(parsed.closure_history, closureHistory);
  assertEquals(parsed.legacy_handoff, legacyHandoff);
  assertEquals(parsed.tags, tags);
  const closed = parseTicketDetail({
    ...fixture,
    state: "closed",
    current_closure: closure,
  });
  assertEquals(closed.state, "closed");
  assertEquals(closed.current_closure, closure);
  assertEquals(closed.closure_history, closureHistory);
  assertEquals(closed.tags, tags);
  const list = parseTicketListResponse({
    workspace_id: "workspace-a",
    limit: 30,
    page,
    invalid_records: [],
    record_authority: "sqlite",
    items: [{
      id: "ticket-id",
      resource_key: "T-1",
      title: "Ticket",
      state: "closed",
      tags,
      priority: "P2",
      record_source: "sqlite",
      workspace_action_priority: "background",
      closure_operation_key: "close-1",
      current_closure: closure,
      legacy_handoff: legacyHandoff,
    }],
  });
  assertEquals(list.items[0].state, "closed");
  assertEquals(list.items[0].tags, tags);
  assertEquals(list.items[0].current_closure, closure);
  assertEquals(list.items[0].legacy_handoff, legacyHandoff);
});

Deno.test("Ticket tag projections reject missing collections and malformed identities, types and unknown fields", () => {
  const parsers = [
    (tags: unknown) => parseTicketDetail({ ...ticketDetailFixture(), tags }),
    (tags: unknown) =>
      parseTicketSummary({
        id: "ticket-id",
        slug: "ticket",
        title: "Ticket",
        kind: "task",
        labels: [],
        priority: "P2",
        status: "Open",
        workflow_state: "open",
        workflow_state_explicit: true,
        tags,
      }),
    (tags: unknown) =>
      parseTicketListResponse({
        workspace_id: "workspace-a",
        limit: 30,
        page,
        invalid_records: [],
        record_authority: "sqlite",
        items: [{
          id: "ticket-id",
          resource_key: "T-1",
          title: "Ticket",
          state: "open",
          priority: "P2",
          record_source: "sqlite",
          workspace_action_priority: "background",
          tags,
        }],
      }),
  ];
  const tag = tags[0];
  for (const parse of parsers) {
    for (const value of [undefined, null, {}, "ready"]) {
      assertThrows(() => parse(value), "tags must be an array");
    }
    for (
      const [value, message] of [
        [{ ...tag, id: undefined }, "id must be a string"],
        [{ ...tag, id: 1 }, "id must be a string"],
        [{ ...tag, id: " " }, "id must be nonempty"],
        [{ ...tag, id: "é".repeat(65) }, "at most 128 UTF-8 bytes"],
        [{ ...tag, workspace_id: false }, "workspace_id must be a string"],
        [{ ...tag, name: null }, "name must be a string"],
        [
          { ...tag, last_operation_key: 1 },
          "last_operation_key must be a string",
        ],
        [{ ...tag, deleted: "false" }, "deleted must be a boolean"],
        [{ ...tag, state: "closed" }, "unknown field"],
      ] as const
    ) {
      assertThrows(() => parse([value]), message);
    }
  }
});

Deno.test("case decoders reject legacy current states and malformed closure judgments", () => {
  const fixture = ticketDetailFixture();
  for (const state of ["planning", "ready", "queued", "inprogress", "done"]) {
    assertThrows(
      () => parseTicketDetail({ ...fixture, state }),
      "state is invalid",
    );
  }
  for (const reason of ["done", { other: 1 }, { other: "ok", extra: true }]) {
    assertThrows(
      () =>
        parseTicketDetail({
          ...fixture,
          current_closure: { ...closure, reason },
        }),
      "Ticket detail.current_closure.reason",
    );
  }
  for (
    const action of ["reopen", { action: "close" }, {
      action: "reopen",
      reason: "completed",
    }, { action: "complete", reason: "completed" }]
  ) {
    assertThrows(
      () =>
        parseTicketDetail({
          ...fixture,
          closure_history: [{ ...closureHistory[0], action }],
        }),
      "Ticket detail.closure_history[0].action",
    );
  }
  assertThrows(
    () => parseTicketDetail({ ...fixture, closure_history: {} }),
    "closure_history must be an array",
  );
  assertThrows(
    () => parseTicketDetail({ ...fixture, closure_operation_key: 1 }),
    "closure_operation_key must be a string",
  );
});

Deno.test("Subject assignment projection preserves identity and legacy audit without singleton normalization", () => {
  const base = {
    workspace_id: "w",
    ticket_id: "t",
    assignment_id: "a",
    role: "orchestrator",
    assigned_by: "Mika",
    assigned_at: "2026-01-01T00:00:00Z",
    current: true,
    tracking: { status: "waiting" },
    last_event_id: "e",
  };
  for (
    const principal of [
      { kind: "subject", subject_id: "subject-a" },
      { kind: "subject", subject_id: "subject-b" },
      { kind: "user", account_id: "alice" },
      { kind: "worker", runtime_id: "r", worker_id: "w" },
      { kind: "workspace_agent", agent_key: "workspace-orchestrator" },
    ]
  ) {
    assertEquals(
      parseAssignmentTrackingProjection({ ...base, principal }, "assignment")
        .principal,
      principal,
    );
  }
  for (
    const principal of [
      { kind: "subject" },
      { kind: "subject", subject_id: 3 },
      { kind: "subject", subject_id: "a", worker_id: "w" },
    ]
  ) {
    assertThrows(
      () =>
        parseAssignmentTrackingProjection({ ...base, principal }, "assignment"),
      "assignment.principal",
    );
  }
});

Deno.test("MR comment decoder retains replay and owner evidence without classifying integration", () => {
  for (const operation of [null, "comment-operation"]) {
    const comment = {
      kind: "comment", event_id: "comment-event", sequence: 2,
      author: { runtime_id: "runtime-a", worker_id: "worker-a" },
      created_at: "2026-09-22T00:00:00Z", body: "Conflict resolved.\nTests passed.",
      operation_id: operation, owner_operation_id: operation === null ? null : "owner-operation",
    };
    const parsed = parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), thread: [comment] });
    const event = parsed.thread[0];
    if (event.kind !== "comment") throw new Error("expected comment");
    assertEquals(event.operation_id, operation);
    assertEquals(event.owner_operation_id, comment.owner_operation_id);
    assertEquals(event.body, comment.body);
    assertThrows(() => parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), thread: [{ ...comment, operation_id: 7 }] }), "operation_id");
  }
});

Deno.test("MR comments accept Backend null authors and preserve Worker authors without inventing identity", () => {
  const worker = { runtime_id: "runtime-a", worker_id: "worker-a" };
  const comment = { kind: "comment", event_id: "failure-comment", sequence: 8,
    created_at: "2026-11-21T00:00:00Z", body: "Push rejected: target moved.",
    operation_id: null, owner_operation_id: null };
  for (const author of [null, worker]) {
    const input = { ...mergeRequestDetailFixture(), thread: [{ ...comment, author }] };
    const parsed = parseMergeRequestDetailResponse(input).thread[0];
    assertEquals(parsed.kind, "comment");
    if (parsed.kind === "comment") {
      assertEquals(parsed.author, author);
      assertEquals(parsed.body, comment.body);
    }
  }
  for (const author of [undefined, "Backend", {}, { worker_id: "invented" }]) {
    assertThrows(() => parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), thread: [{ ...comment, author }] }), "author");
  }
});

Deno.test("MR HTTP review findings retain empty summary bodies, ordered long findings and omitted locations", async () => {
  const fixture = mergeRequestFindingsFixture();
  const result = await loadJson(
    async () => Response.json(fixture), "/merge-requests/MR-1", undefined,
    parseMergeRequestDetailResponse, TICKET_BROWSER_API_LOAD_POLICY,
  );
  assertEquals(result.error, null);
  const review = result.data?.thread[0];
  const expected = fixture.thread[0];
  if (review?.kind !== "review" || expected.kind !== "review") throw new Error("expected review");
  assertEquals(review.body, "");
  assertEquals(review.findings.length, expected.findings.length);
  for (const [index, finding] of expected.findings.entries()) {
    for (const key of ["severity", "body", "code", "path", "line"] as const) {
      assertEquals(review.findings[index][key], finding[key]);
    }
  }
  assertEquals(result.data?.event_page.next_after, 50);
  for (const finding of [
    { severity: "unknown", body: "invalid severity" },
    { severity: "major", body: 7 },
    { severity: "major", body: "invalid path", path: 7 },
    { severity: "major", body: "invalid line", line: -1 },
  ]) {
    assertThrows(() => parseMergeRequestDetailResponse({
      ...fixture, thread: [{ ...expected, findings: [finding] }],
    }), "findings[0]");
  }
});

Deno.test("MR public responses reject the removed publication receipt surface", () => {
  assertThrows(() => parseMergeRequestDetailResponse({ ...mergeRequestDetailFixture(), publications: [] }), "unknown field");
  assertThrows(() => parseMergeRequestListResponse({ items: [{ ...currentMRListFixture(), publications: [] }], next_cursor: null }), "unknown field");
});

Deno.test("Ticket related Worker pages retain flattened records, provenance, null keys and cursors without authority", () => {
  const record = { workspace_id: "workspace-a", ticket_id: "ticket-id", record_id: "record-1", runtime_id: "runtime-retained", worker_id: "worker-retained", actor: "user", at: "2026-01-01T00:00:00Z", provenance: { kind: "added", operation_key: "add-1" }, worker_resource_key: "W-12" };
  const legacy = { ...record, record_id: "record-2", worker_resource_key: null, provenance: { kind: "legacy_assignment", assignment_id: "old-assignment", role: "retained-role" } };
  const page = { workspace_id: "workspace-a", ticket_id: "ticket-id", items: [record, legacy], next_cursor: "opaque-cursor" };
  assertEquals(parseTicketRelatedWorkersResponse(page), page);
  const detail = parseTicketDetail({ ...ticketDetailFixture(), related_workers: page });
  assertEquals(detail.related_workers, page);
  assertEquals("current_worker" in detail, false);
  assertThrows(() => parseTicketDetail({ ...ticketDetailFixture(), current_worker: null }), "unknown field");
  const missing: Record<string, unknown> = { ...ticketDetailFixture() }; delete missing.related_workers;
  assertThrows(() => parseTicketDetail(missing), "must be an object");
  for (const invalid of [
    { ...record, worker_resource_key: "raw-worker-id" },
    { ...record, ticket_id: "different-ticket" },
    { ...record, workspace_id: "different-workspace" },
    { ...record, provenance: { kind: "added" } },
    { ...record, provenance: { kind: "legacy_assignment", role: "worker" } },
    { ...record, provenance: { kind: "current" } },
    { ...record, state: "running" },
    { ...record, worker_resource_key: undefined },
  ]) {
    try { parseTicketRelatedWorkersResponse({ ...page, items: [invalid] }); }
    catch { continue; }
    throw new Error("Invalid related Worker record was accepted");
  }
  assertThrows(() => parseTicketDetail({ ...ticketDetailFixture(), related_workers: { ...page, ticket_id: "other", items: [] } }), "wrong Ticket identity");
});

Deno.test("Ticket query no longer accepts or returns a single current Worker", () => {
  const detail = ticketDetailFixture();
  const { related_workers: _, action_eligibility: _actions, artifacts: _artifacts, artifact_count: _count, assignment_diagnostics: _diagnostics, assignments: _assignments, body: _body, body_truncated: _truncated, closure_history: _history, created_by: _creator, initial_post: _post, event_count: _events, event_page: _page, events: _thread, implementation_reports: _reports, parent_link: _parent, queued_at: _queuedAt, queued_by: _queuedBy, record_source: _source, relations: _relations, resolution: _resolution, risk_flags: _risk, targets: _targets, ...base } = detail;
  const item = { ...base, blocker_count: 0, unresolved_blocker_count: 0, unresolved_review_count: 0, relation_count: 0, matched_fields: [], snippet: null, workspace_action_priority: "background" };
  const response = { items: [item], page, record_authority: "sqlite" };
  assertEquals("current_worker" in parseTicketQueryResponse(response).items[0], false);
  assertThrows(() => parseTicketQueryResponse({ ...response, items: [{ ...item, current_worker: null }] }), "unknown field");
});

Deno.test("Ticket browse rejects unknown totals and incoherent numbered positions rather than showing false zero", () => {
  const fixture = browseFixture();
  const pagination = { page_number: 2, page_size: 30, total_items: 40, total_pages: 2 };
  assertEquals(parseTicketBrowseQueryResponse({ ...fixture, pagination }).pagination, pagination);
  assertEquals(parseTicketBrowseQueryResponse({ ...fixture, state_totals: { open: Number.MAX_SAFE_INTEGER, closed: 0 } }).state_totals.open, Number.MAX_SAFE_INTEGER);
  for (const state_totals of [null, {}, { open: -1, closed: 0 }, { open: 0, closed: "0" }, { open: Number.MAX_SAFE_INTEGER + 1, closed: 0 }]) {
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, state_totals }), "state_totals");
  }
  for (const changed of [{ page_number: 0 }, { page_number: 3 }, { page_size: 0 }, { total_items: -1 }, { total_pages: 3 }]) {
    assertThrows(() => parseTicketBrowseQueryResponse({ ...fixture, pagination: { ...pagination, ...changed } }), "pagination");
  }
});
