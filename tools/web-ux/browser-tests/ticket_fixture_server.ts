import { createHash } from "node:crypto";
import type { ConversationCandidate, ConversationIdentity } from "../../../web/workspace/src/lib/workspace/api/ticket-conversation.ts";
// Synthetic API fixture serving the production static UI; no Worker/Git execution.
import { extname, join, normalize } from "jsr:@std/path@1.1.4";
import {
  fixtureDetail,
  fixturePost,
  fixturePage,
} from "../../../web/workspace/src/lib/workspace/home/dashboard.test-fixtures.ts";
import type {
  TicketDetail,
  TicketBrowseQueryItem,
  TicketQueryItem,
  TicketBrowseQueryRequest,
  WorkspaceTag,
} from "../../../web/workspace/src/lib/generated/ticket-api.ts";
import { emptyLaunchOptions } from "../../../web/workspace/src/lib/workspace/sidebar/worker-launch.test-fixtures.ts";
import { conversationFixture } from "../../../web/workspace/src/lib/workspace/tickets/ticket-conversation.test-fixtures.ts";
const port = Number(Deno.args[0]);
const root = Deno.args[1];
const legacy = Deno.args.includes("--legacy");
const tickets = new Map<string, TicketDetail>();
const people: ConversationCandidate[] = [
  { kind: "user", account_id: "user-mika", display_name: "Mika" },
  { kind: "subject", subject_id: "subject-mika-a", display_name: "Mika" },
  { kind: "subject", subject_id: "subject-mika-b", display_name: "Mika" },
  { kind: "subject", subject_id: "subject-review", display_name: "Review partner" },
];
const conversationMembers = new Map<string, ConversationCandidate[]>();
const bodies: unknown[] = [];
const receipts = new Map<string, { fingerprint: string; result: unknown }>();
const tags: WorkspaceTag[] = [
  {
    id: "tag-investigation",
    name: "Investigation",
    workspace_id: "tickets",
    deleted: false,
    last_operation_key: "create-investigation",
  },
  {
    id: "tag-ui",
    name: "UI",
    workspace_id: "tickets",
    deleted: false,
    last_operation_key: "create-ui",
  },
];
let failure: "none" | "unknown_saved" = "none";
function browseItem(t: TicketDetail): TicketBrowseQueryItem {
  return {
    id: t.id,
    resource_key: t.resource_key,
    title: t.title,
    state: t.state,
    tags: t.tags,
    current_closure: t.current_closure,
    updated_at: t.updated_at,
  };
}
function queryItem(t: TicketDetail): TicketQueryItem {
  return {
    ...browseItem(t),
    priority: t.priority,
    closure_operation_key: t.closure_operation_key,
    content_digest: t.content_digest,
    created_at: t.created_at,
    legacy_handoff: t.legacy_handoff,
    readiness: t.readiness,
    workspace_action_priority: "background",
    evidence: t.evidence,
    merge_request: t.merge_request,
    merge_requests: t.merge_requests,
    matched_fields: [],
    snippet: t.body,
    matching_event: null,
    relation_count: t.relations.outgoing.length,
    blocker_count: t.relations.blockers.length,
    unresolved_blocker_count: t.relations.blockers.length,
    unresolved_review_count: 0,
  };
}
function pageSlice<T>(items: T[], cursor: string | null, limit: number) {
  const offset = Number(cursor ?? 0);
  const slice = items.slice(offset, offset + limit);
  const hasMore = offset + slice.length < items.length;
  return {
    items: slice,
    page: {
      ...fixturePage(slice.length),
      limit,
      sort: "updated_desc",
      has_more: hasMore,
      next_cursor: hasMore ? String(offset + slice.length) : null,
    },
  };
}
function contentDigest(value: TicketDetail): string {
  return createHash("sha256").update("ticket.content.sha256.v1\0").update(
    JSON.stringify([
      value.id,
      value.title,
      value.body,
      value.targets.map(({ repository_key, ref_selector, access }) => ({
        repository_key,
        ref_selector,
        access,
      })),
    ]),
  ).digest("hex");
}
function ticket(key: string) {
  if (!tickets.has(key)) {
    const value: TicketDetail = fixtureDetail(key);
    value.state = "open";
    value.created_at = "2025-12-31T00:00:00Z";
    value.updated_at = "2026-01-02T00:00:00Z";
    value.title = key === "T-2"
      ? "Read-only investigation"
      : key === "T-3"
      ? "Independent review before merge"
      : "Compare options without deciding";
    value.body = key === "T-2"
      ? "Investigate using read-only sources; review is not required."
      : key === "T-3"
      ? "Implement the change, then independent review before merge."
      : "Return options to the user. Do not draw a conclusion.";
    value.tags = [structuredClone(tags[0])];
    if (key === "T-3" || key === "T-35") {
      value.tags.push(structuredClone(tags[1]));
    }
    if (key === "T-3") {
      value.related_workers = {
        workspace_id: value.related_workers.workspace_id, ticket_id: value.id,
        items: [{
          workspace_id: value.related_workers.workspace_id, ticket_id: value.id,
          record_id: "participation-3", runtime_id: "embedded", worker_id: "fixture-worker-3",
          worker_resource_key: "W-3", actor: "fixture-subject", at: "2026-01-01T00:00:00Z",
          provenance: { kind: "historical" },
        }], next_cursor: null,
      };
    }
    if (key === "T-2") {
      value.related_workers = {
        workspace_id: value.related_workers.workspace_id, ticket_id: value.id,
        items: [{
          workspace_id: value.related_workers.workspace_id, ticket_id: value.id,
          record_id: "participation-2", runtime_id: "embedded", worker_id: "fixture-worker-2",
          worker_resource_key: "W-2", actor: "fixture-subject", at: "2026-01-01T00:00:00Z",
          provenance: { kind: "added", operation_key: "add-worker-2" },
        }], next_cursor: null,
      };
    }
    if (key === "T-4") {
      value.title = "Completed investigation with retained history";
      value.body =
        "Investigate and deliver the complete findings, then judge case closure separately.";
      value.state = "closed";
      value.closure_operation_key = "close-T-4";
      value.current_closure = {
        at: "2026-01-02T00:00:00Z",
        author: "fixture-owner",
        reason: "completed",
        explanation: "The requested investigation was delivered",
        operation_key: "close-T-4",
        references: [],
      };
      value.closure_history = [{
        at: value.current_closure.at,
        author: value.current_closure.author,
        explanation: value.current_closure.explanation,
        operation_key: "close-T-4",
        references: [],
        action: { action: "close", reason: "completed" },
        previous_closure_operation_key: null,
      }];
    }
    if (key === "T-2") {
      value.targets = [{
        repository_key: "main",
        ref_selector: "develop",
        access: "read_only",
      }];
    }
    if (key === "T-3") {
      value.merge_requests = [{
        merge_request_id: "mr-1",
        repository_key: "main",
        state: { kind: "implementation" },
        selector_from: "work/fixture",
        selector_to: "develop",
        review_status: "none",
        source_ref_observation: {
          status: "unavailable",
          code: "provider_unavailable",
        },
        current_subject_ref: null,
        review_subject_ref: null,
        review_excerpt: null,
        integration_evidence_error: null,
        updated_at: "2026-01-02T00:00:00Z",
      }];
    }
    value.created_by = "Mika";
    value.initial_post = fixturePost(value.body, { at: value.created_at, body_digest: createHash("sha256").update(value.body).digest("hex") });
  if (key === "T-900") {
    value.title = "Compare deployment options for the shared Workspace";
    value.initial_post.body = "We need a deployment plan that the team can maintain without interrupting active Workers.\n\nPlease compare **a scheduled maintenance window** with **rolling replacement**, including recovery steps and how we preserve ongoing work. Return the trade-offs before choosing an approach.";
    value.events = [
      fixturePost("I checked the current deployment notes. A maintenance window is simpler to operate, but we would need to tell users when new work will pause.\n\nRolling replacement also needs a clear rule for existing sessions; replacing a process is not the same as completing its Ticket.", {
        sequence: 1, event_ref: "discussion-rin", is_initial: false, author: "Rin", at: "2026-01-01T09:15:00Z", edited_at: "2026-01-01T10:05:00Z", edited_by: "Rin",
      }),
      fixturePost("Please include an explicit rollback checkpoint. We should be able to verify the new instance before moving traffic, and keep the original author and timestamp on these notes.\n\nThe final decision can wait until we have both estimates.", {
        sequence: 2, event_ref: "discussion-mika", is_initial: false, author: "Mika", at: "2026-01-02T08:30:00Z",
      }),
      fixturePost("The comparison is ready for review. The two approaches differ mainly in operational complexity and the duration of the pause.\n\n- Maintenance window: lower complexity, visible interruption.\n- Rolling replacement: smaller interruption, more recovery coordination.\n\nNo deployment or case closure has been performed.", {
        sequence: 3, event_ref: "discussion-worker", is_initial: false, author: "Workspace Orchestrator", at: "2026-01-02T11:45:00Z",
      }),
    ];
    value.body = value.initial_post.body!;
    for (const post of [value.initial_post, ...value.events]) {
      post.body_digest = createHash("sha256").update(post.body ?? "").digest("hex");
      post.editable = post.is_initial || post.author === "Rin";
    }
    value.event_count = value.events.length;
    value.event_page = fixturePage(value.events.length);
  }
    if (key === "T-960") {
      const conversation = conversationFixture();
      value.title = "Conversation after Evidence removal (synthetic demo)";
      value.body = "Read and reply to the conversation. The redundant Evidence panel has been removed; saved reports remain accessible.";
      value.initial_post.body = value.body;
      value.initial_post.body_digest = createHash("sha256").update(value.body).digest("hex");
      value.events = [
        ...Array.from({ length: 100 }, (_, sequence) => fixturePost(sequence === 20 ? "Previously saved report: comparison complete" : "Earlier conversation " + sequence, {
          is_initial: false, sequence, event_ref: "post:" + sequence,
          kind: sequence === 20 ? "implementation_report" : "comment",
        })),
        ...conversation.ticket.events,
      ];
      value.event_count = value.events.length;
      value.implementation_reports = [{ event_ref: "post:20", kind: "implementation_report", sequence: 20, author: "Mika", at: "2026-01-01T00:00:00Z", excerpt: "Previously saved report: comparison complete" }];
    }
    tickets.set(key, value);
  }
  const stored = tickets.get(key)!;
  stored.content_digest = contentDigest(stored);
  const value = structuredClone(stored);
  if (legacy) {
    const wire = value as unknown as Record<string, unknown>;
    wire.current_coder = { worker_resource_key: "W-3" };
    delete wire.related_workers;
  }
  return value;
}
function projectedTicket(key: string, workspaceId: string) {
  const value = ticket(key);
  if (key === "T-960") value.events = value.events.slice(-3);
  value.tags = value.tags.map((tag) =>
    tags.find((canonical) => canonical.id === tag.id) ?? tag
  )
    .filter((tag) => !tag.deleted).map((tag) => ({
      ...tag,
      workspace_id: workspaceId,
    }));
  if (workspaceId === "tickets-readonly") {
    value.initial_post.editable = false;
    value.events = value.events.map((post) => ({ ...post, editable: false }));
    value.action_eligibility = { can_set_parent: false };
  }
  if (workspaceId === "tickets-long") {
    value.title +=
      " — Long investigation title with a full comparison and explicit user confirmation "
        .repeat(4);
  }
  return value;
}
function workerSummary(workerId: string, state: string) {
  return {
    worker_id: workerId,
    runtime_id: "embedded",
    host_id: "fixture-host",
    display_name: workerId,
    label: workerId,
    profile: "builtin:orchestrator",
    singleton_key: workerId === "orchestrator-worker"
      ? "workspace-orchestrator"
      : null,
    tags: [],
    workspace: {
      visibility: "shared",
      identity: "tickets",
      workspace_id: "tickets",
    },
    state,
    last_seen_at: "2026-01-02T00:00:00Z",
    pinned: false,
    retention_state: "retained",
    implementation: { kind: "yoi", display_hint: "Fixture Worker" },
    workdir_attachments: [],
    diagnostics: [],
  };
}
Deno.serve({ hostname: "127.0.0.1", port }, async (request) => {
  const url = new URL(request.url);
  if (url.pathname === "/health") return new Response("ok");
  if (url.pathname === "/api/auth/whoami") return Response.json({
    authentication_reference: "fixture-authentication",
    session: { kind: "authenticated", expires_at: "2099-01-01T00:00:00Z" },
    actor: { user_id: "fixture-user", account_id: "fixture-owner", handle: "alice", display_name: "Alice", auth_method: "browser_session" },
  });
  if (url.pathname === "/api/hosting/access") return Response.json({ is_admin: false });
  if (url.pathname === "/fixture-state") return Response.json(bodies);
  if (url.pathname === "/fixture-snapshot") {
    return Response.json({
      tickets: [...tickets.values()],
      receipts: [...receipts.keys()],
    });
  }
  if (url.pathname === "/fixture-control" && request.method === "POST") {
    const control = await request.json();
    if (control.reset) {
      tickets.clear();
      conversationMembers.clear();
      receipts.clear();
      bodies.length = 0;
      failure = "none";
    }
    if (control.failure) failure = control.failure;
    return Response.json({ configured: true });
  }
  if (url.pathname === "/api/workspaces") {
    return Response.json([{
      workspace_id: "tickets",
      display_name: "Shared investigation",
      owner_account_id: "owner",
      state: "active",
      created_at: "2026-01-01T00:00:00Z",
      updated_at: "2026-01-02T00:00:00Z",
    }]);
  }
  const match = url.pathname.match(
    /^(?:\/api\/w|\/workspaces)\/([^/]+)(\/.*)$/,
  );
  if (match) {
    const [, id, path] = match;
    if (path === "/workspace") {
      return Response.json({
        workspace_id: id,
        display_name: "Shared investigation",
        record_authority: "fixture",
        schema_version: 1,
        auth: {
          Passkey: {
            public_urls: [url.origin],
            cookie_name: "fixture",
          },
        },
        permissions: {
          manage_repositories: false,
          manage_secrets: false,
          manage_runtimes: false,
          delete_workspace: false,
          delete_subjects: false,
        },
        extension_points: {
          store: "fixture",
          event_stream: { status: "ready", note: "fixture", diagnostics: [] },
          host_worker_bridge: {
            status: "ready",
            note: "fixture",
            diagnostics: [],
          },
          companion_console: {
            status: "ready",
            note: "fixture",
            diagnostics: [],
          },
        },
      });
    }
    if (path === "/ticket-mentions") return Response.json({ workspace_id: id, items: [], next_cursor: null });
    if (path === "/repositories") {
      return Response.json({
        workspace_id: id,
        items: [{
          repository_key: "main",
          default_selector: "develop",
          kind: "git",
          provider: "git",
          source: { kind: "local_path", uri: "/fixture/main" },
          source_fingerprint: "fixture",
          observed_status: "ready",
          record_authority: "fixture",
        }],
        source: "fixture",
        diagnostics: [],
      });
    }
    if (path === "/orchestrator") {
      return Response.json({
        workspace_id: id,
        online: id === "tickets-running",
        disposition: id === "tickets-running" ? "online" : "offline",
        worker: workerSummary(
          "orchestrator-worker",
          id === "tickets-running" ? "Running" : "Stopped",
        ),
        diagnostics: [],
      });
    }
    if (path === "/workers/launch-options") {
      const options = emptyLaunchOptions(id);
      options.default_profile = "builtin:ticket-worker";
      options.profiles = [{
        id: "builtin:ticket-worker",
        label: "Ticket Worker",
        description: "Intent-led work",
        feature_connections: { subjektiv: false },
      }, {
        id: "builtin:coder",
        label: "Coder",
        description: "Code recipe",
        feature_connections: { subjektiv: false },
      }];
      options.working_directories = [{
        working_directory_id: "read-only-sources",
        source: {
          kind: "external_grant",
          grant_id: "fixture-grant",
          grant_permissions: { read: true, write: false, command: false },
        },
        materializer_kind: "client_hosted_external",
        status: "active",
        cleanliness: "unknown",
      }];
      if (legacy) {
        for (const runtime of options.runtimes) {
          const wire = runtime as unknown as Record<string, unknown>;
          wire.working_directory_required = wire.supports_workdir_attachments;
          delete wire.supports_workdir_attachments;
        }
      }
      return Response.json(options);
    }
    if (path === "/workers/W-2" || path === "/workers/W-3") {
      const running = path === "/workers/W-3";
      return Response.json({
        ...workerSummary(
          running ? "running-worker" : "stopped-worker",
          running ? "Running" : "Stopped",
        ),
        resource_key: running ? "W-3" : "W-2",
        availability: "observed",
      });
    }
    if (path === "/workers") {
      return Response.json({
        workspace_id: id,
        items: [],
        diagnostics: [],
        limit: 100,
        source: "fixture",
      });
    }
    if (path === "/user-notifications") {
      return Response.json({
        workspace_id: id, items: [], removed_ids: [], next_cursor: null, sync_cursor: "0",
      });
    }
    if (path === "/working-directories") {
      return Response.json({ workspace_id: id, items: [], diagnostics: [] });
    }
    if (
      path === "/protocol/ws" && request.headers.get("upgrade") === "websocket"
    ) {
      const { socket, response } = Deno.upgradeWebSocket(request);
      socket.onmessage = (event) => {
        const frame = JSON.parse(String(event.data));
        if (frame?.message?.method === "subscribe_events") {
          socket.send(JSON.stringify({
            protocol_version: 2,
            frame: "response",
            message: {
              result: "subscribed",
              payload: {
                request_id: frame.message.params.request_id,
                subscription_id: `fixture-${frame.message.params.selector.topic}`,
                selector: frame.message.params.selector,
                snapshot: frame.message.params.selector.topic === "workspace_workdirs"
                  ? { topic: "workspace_workdirs", data: { workdirs: [] } }
                  : frame.message.params.selector.topic === "user_notifications"
                  ? { topic: "user_notifications" }
                  : { topic: "workers", data: { workers: [] } },
              },
            },
          }));
        }
      };
      return response;
    }
    if ((path === "/tickets/browse" || path === "/tickets/query") && request.method !== "POST") {
      return Response.json(
        { message: "Use POST with TicketBrowseQueryRequest JSON" },
        { status: 405 },
      );
    }
    if ((path === "/tickets/browse" || path === "/tickets/query") && request.method === "POST") {
      const body: TicketBrowseQueryRequest = await request.json();
      bodies.push({ path, method: request.method, body });
      if (id === "tickets-error") {
        return Response.json({
          message:
            "Ticket query unavailable — recover by retrying the same read",
        }, { status: 503 });
      }
      const keys = id === "tickets-empty"
        ? []
        : id === "tickets-pages" || id === "tickets-numbered"
        ? Array.from({ length: id === "tickets-numbered" ? 200 : 40 }, (_, index) => `T-${index + 1}`)
        : ["T-1", "T-2", "T-3", "T-4"];
      if (id !== "tickets-empty" && tickets.has("T-41") && !keys.includes("T-41")) keys.push("T-41");
      const candidates = keys.map((key) => projectedTicket(key, id)).filter((t) => {
        if (
          body.closure_reason &&
          (t.state !== "closed" ||
            JSON.stringify(t.current_closure?.reason) !==
              JSON.stringify(body.closure_reason))
        ) return false;
        const reasons = t.closure_history.map((entry) =>
          entry.action.action === "reopen"
            ? ""
            : typeof entry.action.reason === "string"
            ? entry.action.reason
            : entry.action.reason.other
        ).join(" ");
        const query = body.query?.toLocaleLowerCase();
        if (
          query &&
          !`${t.resource_key} ${t.title} ${t.body} ${
            t.current_closure?.explanation ?? ""
          } ${reasons}`
            .toLocaleLowerCase().includes(query)
        ) return false;
        if (
          body.tag_ids?.some((tagId) => !t.tags.some((tag) => tag.id === tagId))
        ) return false;
        return true;
      });
      const state_totals = {
        open: candidates.filter((ticket) => ticket.state === "open").length,
        closed: candidates.filter((ticket) => ticket.state === "closed").length,
      };
      const items = candidates.filter((ticket) => !body.states?.length || body.states.includes(ticket.state)).map((ticket) => path === "/tickets/browse" ? browseItem(ticket) : queryItem(ticket));
      if (path === "/tickets/browse") {
        const page_size = Math.max(1, Math.min(body.limit ?? 30, 100));
        const total_pages = Math.max(1, Math.ceil(items.length / page_size));
        const page_number = Math.min(body.page_number ?? 1, total_pages);
        const offset = body.page_number ? String((page_number - 1) * page_size) : body.cursor ?? null;
        const sliced = pageSlice(items, offset, page_size);
        if (body.page_number) sliced.page.next_cursor = null;
        return Response.json({ ...sliced, state_totals,
          pagination: body.page_number ? { page_number, page_size, total_items: items.length, total_pages } : null,
          record_authority: "fixture",
        });
      }
      return Response.json({
        ...pageSlice(items, body.cursor ?? null, body.limit ?? 30),
        record_authority: "fixture",
      });
    }
    if (path === "/ticket-tags") {
      if (request.method === "GET") {
        return Response.json(tags.map((tag) => ({ ...tag, workspace_id: id })));
      }
      if (id === "tickets-readonly") {
        return Response.json({ message: "Permission denied" }, { status: 403 });
      }
      const body = await request.json();
      bodies.push({ path, method: request.method, body });
      const existing = tags.find((tag) => tag.id === body.action.tag_id);
      if (body.action.kind === "create") {
        const tag = {
          id: `tag-${tags.length + 1}`,
          name: body.action.name,
          workspace_id: id,
          last_operation_key: body.operation_key,
          deleted: false,
        };
        tags.push(tag);
        return Response.json(tag);
      }
      if (!existing) {
        return Response.json({ message: "Tag unavailable" }, { status: 404 });
      }
      if (
        body.action.expected_last_operation_key !== existing.last_operation_key
      ) {
        return Response.json({ message: "Tag changed; refresh" }, {
          status: 409,
        });
      }
      if (body.action.kind === "rename") existing.name = body.action.name;
      if (body.action.kind === "delete") {
        existing.deleted = true;
        for (const value of tickets.values()) {
          value.tags = value.tags.filter((tag) => tag.id !== existing.id);
        }
      }
      existing.last_operation_key = body.operation_key;
      return Response.json(existing);
    }
    if (path === "/tickets" && request.method === "POST") {
      if (id === "tickets-readonly") {
        return Response.json({
          message: "Permission denied; read-only fixture",
        }, { status: 403 });
      }
      const body = await request.json();
      bodies.push({ path, body });
      ticket("T-41");
      const created = tickets.get("T-41")!;
      created.tags = [];
      created.title = body.title;
      created.body = body.body;
      created.initial_post = fixturePost(body.body, { at: created.created_at, body_digest: createHash("sha256").update(body.body).digest("hex") });
      created.targets = body.targets ?? [];
      return Response.json({
        id: created.id,
        resource_key: "T-41",
        slug: "fixture",
        status: "Open",
      });
    }
    if (path === "/tickets") {
      const items = ["T-1", "T-2", "T-3", "T-4"].map(ticket).filter((t) =>
        !url.searchParams.has("states") ||
        url.searchParams.get("states")!.split(",").includes(t.state)
      );
      return Response.json({
        workspace_id: id,
        items: items.map((t) => ({
          id: t.id,
          resource_key: t.resource_key,
          title: t.title,
          state: t.state,
          tags: t.tags,
          closure_operation_key: t.closure_operation_key,
          current_closure: t.current_closure,
          priority: t.priority,
          updated_at: t.updated_at,
          queued_at: t.queued_at,
          queued_by: t.queued_by,
          record_source: "fixture",
          workspace_action_priority: "background",
        })),
        invalid_records: [],
        record_authority: "fixture",
        limit: 30,
        page: fixturePage(items.length),
      });
    }
    const tm = path.match(/^\/tickets\/([^/]+)(.*)$/);
    if (tm) {
      const key = decodeURIComponent(tm[1]).match(/T-\d+/)?.[0] ?? "T-1";
      const stored = tickets.get(key) ?? (ticket(key), tickets.get(key)!);
      const suffix = tm[2];
      if (suffix === "/parent" && request.method === "GET") return Response.json(stored.parent_link);
      if (suffix === "/children" && request.method === "GET") return Response.json({ parent_ticket_id: stored.id, items: [], next_cursor: null, has_more: false });
      if (key === "T-960" && ["/conversation-members", "/conversation-candidates"].includes(suffix)) return Response.json(conversationFixture().directory);
      if (suffix === "/conversation-members") return Response.json({ candidates: conversationMembers.get(key) ?? people.slice(0, 2), next_cursor: null });
      if (suffix === "/conversation-candidates") return Response.json(url.searchParams.has("cursor")
        ? { candidates: people.slice(2), next_cursor: null }
        : { candidates: people.slice(0, 2), next_cursor: "people-2" });
      if (suffix === "/show" && key === "T-960") {
        const body = await request.json();
        bodies.push({ path, method: request.method, body });
        const before = Number(body.event_cursor ?? Infinity);
        const result = projectedTicket(key, id);
        result.events = stored.events.filter(post => post.sequence < before).slice(-100);
        return Response.json(result);
      }
      if (suffix === "/conversation-comments" && request.method === "POST") {
        const body = await request.json();
        bodies.push({ path, method: request.method, body });
        if (id === "tickets-readonly") return new Response(null, { status: 403 });
        const previous = receipts.get(body.operation_key);
        if (previous) return previous.fingerprint === JSON.stringify(body)
          ? Response.json(previous.result)
          : Response.json({ message: "Operation key conflict" }, { status: 409 });
        const sequence = stored.events.at(-1)?.sequence ?? -1;
        const eventRef = "post:" + (sequence + 1);
        const at = "2026-01-03T00:00:00Z";
        const author = { kind: "user", account_id: "u-1" };
        stored.events.push(fixturePost(body.body, {
          is_initial: false, event_ref: eventRef, sequence: sequence + 1, author: "Mika", at,
          attributes: { conversation_author: JSON.stringify(author), mentions: JSON.stringify(body.mentions), ...(body.reply_to ? { reply_to: body.reply_to } : {}) },
        }));
        stored.event_count = stored.events.length;
        const members = conversationMembers.get(key) ?? people.slice(0, 2);
        const mentioned = (body.mentions as ConversationIdentity[]).map((mention) => people.find((person) => person.kind === mention.kind && (person.kind === "user" ? person.account_id === (mention as { account_id: string }).account_id : person.subject_id === (mention as { subject_id: string }).subject_id))).filter((person): person is ConversationCandidate => person !== undefined);
        conversationMembers.set(key, [...new Map([...members, ...mentioned].map((person) => [JSON.stringify(person), person])).values()]);
        const result = { ticket_id: stored.id, event_ref: eventRef, operation_key: body.operation_key, author, body: body.body, mentions: body.mentions, reply_to: body.reply_to, at };
        receipts.set(body.operation_key, { fingerprint: JSON.stringify(body), result });
        return Response.json(result);
      }

      if (suffix.startsWith("/posts/")) {
        const eventRef = decodeURIComponent(suffix.slice("/posts/".length));
        const post = [stored.initial_post, ...stored.events].find((post) => post.event_ref === eventRef);
        if (!post) return Response.json({ message: "Post not found" }, { status: 404 });
        if (request.method === "GET") return Response.json(post);
        if (request.method !== "PATCH") return new Response(null, { status: 405 });
        if (id === "tickets-readonly" || !post.editable || post.kind !== "comment") return new Response(null, { status: 403 });
        const body = await request.json();
        bodies.push({ path, method: request.method, body });
        if (body.expected_body_digest !== post.body_digest) return Response.json({ message: "Post update conflict" }, { status: 409 });
        post.body = body.body;
        post.body_digest = createHash("sha256").update(body.body).digest("hex");
        post.edited_at = "2026-01-04T12:30:00Z";
        post.edited_by = post.author;
        if (post.is_initial) stored.body = post.body ?? "";
        return Response.json(projectedTicket(key, id));
      }

      if (!["", "/events", "/case", "/tags", "/show"].includes(suffix)) {
        return Response.json({ message: "Unavailable fixture resource" }, { status: 404 });
      }
      if (request.method !== "GET" && id === "tickets-readonly") {
        return Response.json({
          message: "Permission denied; read-only fixture",
        }, { status: 403 });
      }
      if (request.method !== "GET" && ["/case", "/tags"].includes(suffix)) {
        const body = await request.json();
        bodies.push({ path, method: request.method, body });
        const operationKey = body.operation_key;
        if (!operationKey) {
          return Response.json({ message: "Operation identity required" }, {
            status: 400,
          });
        }
        const fingerprint = JSON.stringify({
          path,
          method: request.method,
          body,
        });
        const receipt = receipts.get(operationKey);
        if (receipt) {
          return receipt.fingerprint === fingerprint
            ? Response.json(receipt.result)
            : Response.json({ message: "Operation identity conflict" }, {
              status: 409,
            });
        }
        const injected = failure;
        failure = "none";
        let result: unknown;
        if (suffix === "/tags") {
          if (
            JSON.stringify(body.expected_tag_ids.toSorted()) !==
              JSON.stringify(stored.tags.map((tag) => tag.id).toSorted())
          ) {
            return Response.json({ message: "Tag set conflict" }, {
              status: 409,
            });
          }
          stored.tags = tags.filter((tag) =>
            !tag.deleted && body.tag_ids.includes(tag.id)
          );
          result = stored.tags;
        } else {
          if (
            body.expected_content_digest !== stored.content_digest ||
            body.expected_state !== stored.state ||
            body.expected_closure_operation_key !== stored.closure_operation_key
          ) {
            return Response.json({ message: "Case judgment conflict" }, {
              status: 409,
            });
          }
          const { action } = body;
          const previousState = stored.state;
          stored.closure_history.push({
            action,
            at: "2026-01-03T00:00:00Z",
            author: "fixture-owner",
            explanation: body.explanation,
            operation_key: operationKey,
            previous_closure_operation_key: stored.closure_operation_key,
            references: body.references ?? [],
          });
          if (action.action === "reopen") {
            stored.state = "open";
            stored.current_closure = null;
          } else {
            stored.state = "closed";
            stored.closure_operation_key = operationKey;
            stored.current_closure = {
              at: "2026-01-03T00:00:00Z",
              author: "fixture-owner",
              explanation: body.explanation,
              operation_key: operationKey,
              reason: action.reason,
              references: body.references ?? [],
            };
          }
          stored.events.push({
            is_initial: false, edited_at: null, edited_by: null, author_worker_key: null, edited_by_worker_key: null, body_truncated: false,
            body_digest: createHash("sha256").update(body.explanation).digest("hex"), editable: false,
            sequence: stored.events.length,
            kind: action.action === "close" ? "close" : "state_changed",
            heading: action.action === "close" ? "Closed" : "State changed",
            author: "fixture-owner",
            at: "2026-01-03T00:00:00Z",
            from: previousState,
            to: stored.state,
            status: stored.state,
            state_field: "case",
            reason: body.explanation,
            body: body.explanation,
            references: body.references ?? [],
            attributes: { operation_key: operationKey },
            event_ref: `event-${stored.events.length}`,
          });
          stored.event_count = stored.events.length;
          result = {
            id: stored.id,
            resource_key: key,
            slug: "fixture",
            kind: "task",
            labels: [],
            tags: stored.tags,
            title: stored.title,
            priority: stored.priority,
            status: stored.state === "open" ? "Open" : "Closed",
            workflow_state: stored.state,
            workflow_state_explicit: true,
          };
        }
        receipts.set(operationKey, {
          fingerprint,
          result: structuredClone(result),
        });
        if (injected === "unknown_saved") {
          return Response.json({
            message: "Outcome unknown; operation may already be saved",
          }, { status: 503 });
        }
        return Response.json(result);
      }
      if (request.method !== "GET") {
        const body = await request.json();
        bodies.push({ path, body });
        if (url.searchParams.get("failure")) {
          return Response.json({
            message: "Outcome unknown; refresh before retry",
          }, {
            status: 503,
          });
        }
        const stored = tickets.get(key) ?? (ticket(key), tickets.get(key)!);
        if (
          body.expected_content_digest &&
          body.expected_content_digest !== stored.content_digest
        ) {
          return Response.json(
            { message: "Ticket content conflict; refresh" },
            { status: 409 },
          );
        }
        if (tm[2] === "/events") {
          stored.events.push({
            is_initial: false, edited_at: null, edited_by: null, author_worker_key: null, edited_by_worker_key: null, body_truncated: false,
            body_digest: createHash("sha256").update(body.body).digest("hex"), editable: body.role === "comment",
            author: "Mika", at: "2026-01-03T00:00:00Z",
            sequence: stored.events.length,
            kind: body.role,
            body: body.body,
            references: [],
            attributes: {},
            event_ref: `event-${stored.events.length}`,
          });
        } else if (request.method === "PATCH") {
          if (body.target) stored.targets = body.target.targets ?? [];
          if (body.title) stored.title = body.title;
          if (body.body) stored.body = body.body;
        }
        stored.content_digest = contentDigest(stored);
        stored.event_count = stored.events.length;
      }
      return Response.json(projectedTicket(key, id));
    }
    return Response.json({ message: "Unavailable fixture resource" }, {
      status: 404,
    });
  }
  const relative = normalize(url.pathname.replace(/^\/+/, "") || "index.html");
  if (relative.startsWith("..")) {
    return new Response("not found", { status: 404 });
  }
  const mime: Record<string, string> = {
    ".html": "text/html",
    ".js": "text/javascript",
    ".css": "text/css",
    ".woff2": "font/woff2",
    ".svg": "image/svg+xml",
  };
  let file = join(root, relative);
  try {
    if ((await Deno.stat(file)).isDirectory) file = join(file, "index.html");
    return new Response(await Deno.readFile(file), {
      headers: {
        "content-type": mime[extname(file)] ?? "application/octet-stream",
      },
    });
  } catch {
    return new Response(await Deno.readFile(join(root, "index.html")), {
      headers: { "content-type": "text/html" },
    });
  }
});
